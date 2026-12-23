//! How far messages moved between two of the app's frames, by its pixels.
//!
//! While messages scroll, the app says where they are only every tenth of a
//! second or so, though it draws them somewhere else each frame. So the
//! frames are compared: a few narrow columns of the list are read from the
//! copy of what the app draws (`mirror`), and what's in one frame is looked
//! for higher or lower in the next.
//!
//! shortcut: the copy is only of the app's main window, so this is only for
//! when that's the only one.

use std::ops::RangeInclusive;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIKeyedMutex;
use windows::core::{Interface, Result};

use crate::dock::Rect;
use crate::mirror::{self, Shared};

/// How many columns are read, and how wide each is.
const COLUMNS: usize = 16;
const COLUMN_WIDTH: usize = 4;
/// How long to wait for the app to finish copying a frame.
const WAIT_MS: u32 = 16;
/// The furthest messages are looked for from where they were.
const FURTHEST: i32 = 300;
/// How far around where they'd be at the same speed they're looked for first:
/// looking everywhere takes most of a frame.
const NEAR: i32 = 12;
/// How much brighter or darker than the pixel above one is to be an edge.
const EDGE: u8 = 16;
/// How different two pixels may be to count as the same: the message under
/// the pointer has another background.
const SAME: u8 = 10;
/// The fewest edges to go by.
const FEWEST: u32 = 24;
/// The least share of the edges that has to be found again. Low, as animated
/// pictures change meanwhile.
const LEAST: f32 = 0.4;
/// And the least when only looking near.
const SURELY: f32 = 0.7;
/// How much better the best place has to be than any other.
const CLEARLY: f32 = 1.15;

/// The columns of one frame.
#[derive(Clone, Default)]
pub(super) struct Strips {
    rows: usize,
    /// How bright each pixel is, column by column.
    light: Vec<u8>,
    /// 1 for each pixel that's an edge.
    edges: Vec<u8>,
}

impl Strips {
    fn new(rows: usize, light: Vec<u8>) -> Self {
        let mut edges = vec![0; light.len()];
        for (column, edges) in light.chunks(rows).zip(edges.chunks_mut(rows)) {
            for y in 1..rows {
                edges[y] = u8::from(column[y].abs_diff(column[y - 1]) > EDGE);
            }
        }
        Strips { rows, light, edges }
    }

    /// How far down what's in these columns moved to where it is in `next`.
    /// `last`: how far it did in the frame before, where it's looked for
    /// first. `None` if that can't be told.
    pub(super) fn moved(&self, next: &Strips, last: i32) -> Option<i32> {
        if self.rows != next.rows || self.light.len() != next.light.len() || self.rows == 0 {
            return None;
        }
        if self.light == next.light {
            return Some(0);
        }
        let furthest = FURTHEST.min(self.rows as i32 / 2);
        let near = (last - NEAR).max(-furthest)..=(last + NEAR).min(furthest);
        self.best(next, near, SURELY)
            .or_else(|| self.best(next, -furthest..=furthest, LEAST))
    }

    /// The one of the distances that fits best, if it's clearly the best and
    /// at least `least` of the edges are found there.
    fn best(&self, next: &Strips, by: RangeInclusive<i32>, least: f32) -> Option<i32> {
        let scores: Vec<(i32, f32)> = by.map(|by| (by, self.score(next, by))).collect();
        let (best, score) = *scores.iter().max_by(|a, b| a.1.total_cmp(&b.1))?;
        let other = scores
            .iter()
            .filter(|(by, _)| by.abs_diff(best) > 2)
            .map(|(_, score)| *score)
            .fold(0.0, f32::max);
        (score >= least && score > other * CLEARLY).then_some(best)
    }

    /// The share of the edges that are in `next` too, `by` further down.
    fn score(&self, next: &Strips, by: i32) -> f32 {
        let skip = by.unsigned_abs() as usize;
        let (from, to) = if by < 0 { (skip, 0) } else { (0, skip) };
        let rows = self.rows - skip;
        let (mut found, mut all) = (0u32, 0u32);
        for column in 0..self.light.len() / self.rows {
            let start = column * self.rows;
            let (a, b) = (start + from, start + to);
            let (light, edges) = (&self.light[a..a + rows], &self.edges[a..a + rows]);
            let (next_light, next_edges) = (&next.light[b..b + rows], &next.edges[b..b + rows]);
            for y in 0..rows {
                let same = u8::from(light[y].abs_diff(next_light[y]) <= SAME);
                found += u32::from(edges[y] & next_edges[y] & same);
                all += u32::from(edges[y] + next_edges[y]);
            }
        }
        if all < 2 * FEWEST {
            return 0.0;
        }
        (2 * found) as f32 / all as f32
    }
}

/// The copy of the app's drawing, opened on our device.
struct Opened {
    shared: Shared,
    texture: ID3D11Texture2D,
    mutex: IDXGIKeyedMutex,
    size: (i32, i32),
}

/// Reads columns of the app's frames, with a device of its own.
pub(super) struct Frames {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    opened: Option<Opened>,
    /// Where the columns are copied to be read, and how many rows it has.
    staging: Option<(ID3D11Texture2D, usize)>,
}

impl Frames {
    pub(super) fn new() -> Result<Self> {
        let device = crate::layer::create_device()?;
        // SAFETY: a plain COM call on our own device.
        let context = unsafe { device.GetImmediateContext()? };
        Ok(Frames {
            device,
            context,
            opened: None,
            staging: None,
        })
    }

    /// The columns of `list` (client pixels) as the app last drew them.
    /// `None` if they can't be read.
    pub(super) fn read(&mut self, list: Rect) -> Option<Strips> {
        let shared = mirror::shared()?;
        if self.opened.as_ref().is_none_or(|o| o.shared != shared) {
            self.opened = self.open(shared).ok();
        }
        let size = self.opened.as_ref()?.size;
        let list = list.intersect(&Rect::new(0, 0, size.0, size.1))?;
        // Text starts at the left; at the right there may be nothing but the
        // scrollbar.
        let apart = list.width() * 2 / 3 / COLUMNS as i32;
        if apart < COLUMN_WIDTH as i32 || list.height() < 2 {
            return None;
        }
        self.columns(list, apart).ok().flatten()
    }

    fn open(&self, shared: Shared) -> Result<Opened> {
        // SAFETY: plain COM calls on our live device; the handle is the app's
        // shared copy, which stays alive while the app holds it.
        unsafe {
            let mut texture: Option<ID3D11Texture2D> = None;
            self.device
                .OpenSharedResource(HANDLE(shared.handle as _), &mut texture)?;
            let texture = texture.expect("OpenSharedResource succeeded without a texture");
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            Ok(Opened {
                shared,
                mutex: texture.cast()?,
                texture,
                size: (desc.Width as i32, desc.Height as i32),
            })
        }
    }

    /// Reads the columns, `apart` from one another. `list` lies in the copy.
    fn columns(&mut self, list: Rect, apart: i32) -> Result<Option<Strips>> {
        let rows = list.height() as usize;
        if self.staging.as_ref().is_none_or(|(_, r)| *r != rows) {
            self.staging = Some((self.make_staging(rows)?, rows));
        }
        let (Some((staging, _)), Some(opened)) = (&self.staging, &self.opened) else {
            return Ok(None);
        };
        // SAFETY: plain COM calls on our own device. The copy is used only
        // while its key is held; the boxes lie inside it, and side by side
        // inside the staging texture. What's mapped is read within its rows.
        unsafe {
            if !mirror::acquire(&opened.mutex, WAIT_MS) {
                return Ok(None);
            }
            for column in 0..COLUMNS {
                let left = (list.left + apart * column as i32 + apart / 2) as u32;
                self.context.CopySubresourceRegion(
                    staging,
                    0,
                    (column * COLUMN_WIDTH) as u32,
                    0,
                    0,
                    &opened.texture,
                    0,
                    Some(&D3D11_BOX {
                        left,
                        top: list.top as u32,
                        front: 0,
                        right: left + COLUMN_WIDTH as u32,
                        bottom: list.bottom as u32,
                        back: 1,
                    }),
                );
            }
            opened.mutex.ReleaseSync(0)?;
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let mut light = vec![0; COLUMNS * rows];
            for y in 0..rows {
                let row = std::slice::from_raw_parts(
                    (mapped.pData as *const u8).add(y * mapped.RowPitch as usize),
                    COLUMNS * COLUMN_WIDTH * 4,
                );
                for (column, pixels) in row.chunks(COLUMN_WIDTH * 4).enumerate() {
                    let sum: u32 = pixels
                        .chunks(4)
                        .map(|p| u32::from(p[0]) + 2 * u32::from(p[1]) + u32::from(p[2]))
                        .sum();
                    light[column * rows + y] = (sum / (4 * COLUMN_WIDTH as u32)) as u8;
                }
            }
            self.context.Unmap(staging, 0);
            Ok(Some(Strips::new(rows, light)))
        }
    }

    fn make_staging(&self, rows: usize) -> Result<ID3D11Texture2D> {
        let mut texture = None;
        // SAFETY: a plain COM call; the descriptor outlives it.
        unsafe {
            self.device.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: (COLUMNS * COLUMN_WIDTH) as u32,
                    Height: rows as u32,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                },
                None,
                Some(&mut texture),
            )?;
        }
        Ok(texture.expect("CreateTexture2D succeeded without a texture"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROWS: usize = 600;

    /// Something like lines of text: `seed` picks which, `from` how far the
    /// page is scrolled.
    fn page(from: usize, seed: u32) -> Vec<u8> {
        let mut light = Vec::new();
        for column in 0..COLUMNS as u32 {
            for y in from..from + ROWS {
                let line = (y / 22) as u32;
                let mut n = (line * 31 + column + seed).wrapping_mul(2_654_435_761);
                n ^= (y % 22) as u32 * 0x9e37;
                n = n.wrapping_mul(2_654_435_761) >> 24;
                light.push(if y % 22 < 14 && n > 120 { n as u8 } else { 38 });
            }
        }
        light
    }

    #[test]
    fn finds_how_far_a_page_scrolled() {
        let old = Strips::new(ROWS, page(300, 1));
        for by in [-250i32, -34, -1, 0, 1, 11, 180] {
            let new = Strips::new(ROWS, page((300 - by) as usize, 1));
            assert_eq!(old.moved(&new, 0), Some(by));
            assert_eq!(old.moved(&new, by + 5), Some(by));
        }
    }

    #[test]
    fn a_picture_that_changes_does_not_matter() {
        let mut old = page(300, 1);
        let mut new = page(290, 1);
        // Over half the height of a third of the columns.
        for column in 0..COLUMNS / 3 {
            let rows = column * ROWS..column * ROWS + ROWS / 2;
            old[rows.clone()].copy_from_slice(&page(0, 7)[rows.clone()]);
            new[rows.clone()].copy_from_slice(&page(0, 9)[rows]);
        }
        let (old, new) = (Strips::new(ROWS, old), Strips::new(ROWS, new));
        assert_eq!(old.moved(&new, 0), Some(10));
    }

    #[test]
    fn another_page_or_an_empty_one_says_nothing() {
        let old = Strips::new(ROWS, page(300, 1));
        assert_eq!(old.moved(&Strips::new(ROWS, page(300, 50)), 0), None);
        let empty = Strips::new(ROWS, vec![38; COLUMNS * ROWS]);
        assert_eq!(old.moved(&empty, 0), None);
        assert_eq!(old.moved(&Strips::default(), 0), None);
    }
}
