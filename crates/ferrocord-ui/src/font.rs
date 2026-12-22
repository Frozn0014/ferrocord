//! Discord's own font, gg sans, for the overlay's text.
//!
//! Phoenix builds its fonts into its executable and hands them to its own
//! DirectWrite collection, which no one else can open, and ships no font
//! files. But the executable is mapped in this process, so the fonts are in
//! memory already: [`load`] looks through the image's sections for OpenType
//! fonts, picks gg sans at the weight wanted, and egui reads it from there,
//! without a copy. Nothing of Discord's is shipped with Ferrocord.
//!
//! The search is a few hundred milliseconds over a large image, so it runs
//! once, on its own thread; until it's done, or if Discord stops building in
//! gg sans, egui's own fonts are used.

// Only the overlay loads the font; the tests use the parsing everywhere.
#![cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]

#[cfg(any(windows, target_os = "linux"))]
use std::sync::OnceLock;

#[cfg(any(windows, target_os = "linux"))]
use crate::log::log;

/// The family looked for, as its name table gives it.
const FAMILY: &str = "gg sans";
/// The weight wanted, as OS/2 gives it: Discord's body text is medium.
const WEIGHT: u16 = 500;

/// A font found in the image: where, and what it says it is.
#[derive(Debug, Clone, PartialEq)]
pub struct Face {
    pub start: usize,
    pub len: usize,
    pub family: String,
    pub subfamily: String,
    pub weight: u16,
    pub italic: bool,
}

#[cfg(any(windows, target_os = "linux"))]
static FOUND: OnceLock<Option<&'static [u8]>> = OnceLock::new();

/// The font to use, once the search is done and if it found one.
#[cfg(any(windows, target_os = "linux"))]
pub fn discord() -> Option<&'static [u8]> {
    FOUND.get().copied().flatten()
}

/// Starts looking for the font, once.
#[cfg(any(windows, target_os = "linux"))]
pub fn load() {
    static STARTED: OnceLock<()> = OnceLock::new();
    if STARTED.set(()).is_err() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("ferrocord-font".into())
        .spawn(|| {
            let found = crate::guard::guarded("font search", search).flatten();
            let _ = FOUND.set(found);
            crate::window::repaint_all();
        });
    if let Err(e) = spawned {
        log!("couldn't start looking for Discord's font: {e}");
        let _ = FOUND.set(None);
    }
}

#[cfg(any(windows, target_os = "linux"))]
fn search() -> Option<&'static [u8]> {
    let started = std::time::Instant::now();
    let mut faces = Vec::new();
    for section in image_sections() {
        faces.extend(find(section).into_iter().map(|face| (section, face)));
    }
    let families: std::collections::BTreeSet<_> = faces.iter().map(|(_, f)| &f.family).collect();
    log!(
        "found {} fonts in the app in {} ms: {families:?}",
        faces.len(),
        started.elapsed().as_millis()
    );
    let (section, face) = pick(faces.iter().map(|(s, f)| (*s, f)), FAMILY, WEIGHT)?;
    log!("drawing text in {} {}", face.family, face.subfamily);
    Some(&section[face.start..face.start + face.len])
}

/// The upright face of `family` with the weight nearest `weight`.
fn pick<'a, S>(
    faces: impl Iterator<Item = (S, &'a Face)>,
    family: &str,
    weight: u16,
) -> Option<(S, &'a Face)> {
    faces
        .filter(|(_, f)| f.family.eq_ignore_ascii_case(family) && !f.italic)
        .min_by_key(|(_, f)| f.weight.abs_diff(weight))
}

/// The initialised, readable sections of the process's executable, which
/// stay mapped as long as the process runs.
#[cfg(windows)]
fn image_sections() -> Vec<&'static [u8]> {
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;

    const READ: u32 = 0x4000_0000;
    const UNINITIALIZED: u32 = 0x0000_0080;
    let Ok(module) = (unsafe { GetModuleHandleW(None) }) else {
        return Vec::new();
    };
    let base = module.0 as *const u8;
    // SAFETY: the executable's module is mapped for the life of the process
    // and starts with its headers, which the loader checked: the DOS header
    // points at the PE header, whose file header gives the section table's
    // place and length. Sections are read only within the sizes they give.
    unsafe {
        let read32 = |at: usize| (base.add(at) as *const u32).read_unaligned();
        let read16 = |at: usize| (base.add(at) as *const u16).read_unaligned();
        let pe = read32(0x3c) as usize;
        if read32(pe) != 0x0000_4550 {
            return Vec::new();
        }
        let file = pe + 4;
        let count = read16(file + 2) as usize;
        let table = file + 20 + read16(file + 16) as usize;
        (0..count)
            .map(|i| table + i * 40)
            .filter(|&s| read32(s + 36) & READ != 0 && read32(s + 36) & UNINITIALIZED == 0)
            .map(|s| {
                let len = read32(s + 8).min(read32(s + 16)) as usize;
                std::slice::from_raw_parts(base.add(read32(s + 12) as usize), len)
            })
            .collect()
    }
}

/// The same on Linux: the executable's read-only data.
#[cfg(target_os = "linux")]
fn image_sections() -> Vec<&'static [u8]> {
    crate::linux::got::executable_data()
}

/// The OpenType fonts in `bytes`, by their headers: a version, a table
/// count with the binary-search fields that go with it, and a table
/// directory inside `bytes` that has a name table.
pub fn find(bytes: &[u8]) -> Vec<Face> {
    let mut faces = Vec::new();
    let mut at = 0;
    while at + 12 <= bytes.len() {
        let version = &bytes[at..at + 4];
        if (version == [0, 1, 0, 0] || version == b"OTTO")
            && let Some(face) = face_at(bytes, at)
        {
            at += face.len.max(1);
            faces.push(face);
            continue;
        }
        at += 1;
    }
    faces
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn face_at(bytes: &[u8], start: usize) -> Option<Face> {
    let font = &bytes[start..];
    let tables = u16_at(font, 4)? as usize;
    if !(4..=64).contains(&tables) {
        return None;
    }
    let search_range = 16 * (1usize << tables.ilog2());
    if u16_at(font, 6)? as usize != search_range
        || u16_at(font, 8)? as usize != tables.ilog2() as usize
        || u16_at(font, 10)? as usize != tables * 16 - search_range
    {
        return None;
    }
    let mut end = 12 + tables * 16;
    let (mut name, mut os2) = (None, None);
    for i in 0..tables {
        let entry = 12 + i * 16;
        let tag = font.get(entry..entry + 4)?;
        let offset = u32_at(font, entry + 8)? as usize;
        let len = u32_at(font, entry + 12)? as usize;
        let table_end = offset.checked_add(len)?;
        if table_end > font.len() {
            return None;
        }
        end = end.max(table_end);
        match tag {
            b"name" => name = Some(&font[offset..table_end]),
            b"OS/2" => os2 = Some(&font[offset..table_end]),
            _ => {}
        }
    }
    let name = name?;
    let text = |id| name_string(name, id);
    let family = text(16).or_else(|| text(1))?;
    let subfamily = text(17).or_else(|| text(2)).unwrap_or_default();
    let weight = os2.and_then(|t| u16_at(t, 4)).unwrap_or(400);
    let italic = os2
        .and_then(|t| u16_at(t, 62))
        .map_or(subfamily.to_ascii_lowercase().contains("italic"), |s| {
            s & 1 != 0
        });
    Some(Face {
        start,
        len: end,
        family,
        subfamily,
        weight,
        italic,
    })
}

/// Name `id` from a name table, in Windows Unicode English if it's there,
/// else the first Unicode one.
fn name_string(table: &[u8], id: u16) -> Option<String> {
    let count = u16_at(table, 2)? as usize;
    let strings = u16_at(table, 4)? as usize;
    let mut best = None;
    for i in 0..count {
        let r = 6 + i * 12;
        let (platform, encoding, language) = (
            u16_at(table, r)?,
            u16_at(table, r + 2)?,
            u16_at(table, r + 4)?,
        );
        if u16_at(table, r + 6)? != id || !(platform == 0 || (platform == 3 && encoding == 1)) {
            continue;
        }
        let len = u16_at(table, r + 8)? as usize;
        let offset = strings + u16_at(table, r + 10)? as usize;
        let units: Vec<u16> = table
            .get(offset..offset + len)?
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_be_bytes(c))
            .collect();
        let text = String::from_utf16(&units).ok()?;
        if platform == 3 && language == 0x409 {
            return Some(text);
        }
        best.get_or_insert(text);
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A font with only the tables `find` reads: a name table and OS/2.
    fn font(family: &str, subfamily: &str, weight: u16, italic: bool) -> Vec<u8> {
        let utf16 = |s: &str| {
            s.encode_utf16()
                .flat_map(u16::to_be_bytes)
                .collect::<Vec<u8>>()
        };
        let (f, s) = (utf16(family), utf16(subfamily));
        let mut name = Vec::new();
        name.extend([0, 0, 0, 2, 0, 30]);
        for (id, len, offset) in [(1u16, f.len(), 0), (2, s.len(), f.len())] {
            for v in [3u16, 1, 0x409, id, len as u16, offset as u16] {
                name.extend(v.to_be_bytes());
            }
        }
        name.extend(&f);
        name.extend(&s);
        let mut os2 = vec![0u8; 64];
        os2[4..6].copy_from_slice(&weight.to_be_bytes());
        os2[62..64].copy_from_slice(&(italic as u16).to_be_bytes());
        // Four tables, the fewest `find` takes; two are empty.
        let tables: [(&[u8; 4], &[u8]); 4] = [
            (b"OS/2", &os2),
            (b"cmap", &[]),
            (b"head", &[]),
            (b"name", &name),
        ];
        let mut out = vec![0, 1, 0, 0, 0, 4, 0, 64, 0, 2, 0, 0];
        let mut offset = 12 + 16 * tables.len();
        for (tag, data) in tables {
            out.extend(tag);
            out.extend([0; 4]);
            out.extend((offset as u32).to_be_bytes());
            out.extend((data.len() as u32).to_be_bytes());
            offset += data.len();
        }
        for (_, data) in tables {
            out.extend(data);
        }
        out
    }

    /// Lists the fonts in an executable given by `FERROCORD_FONT_EXE`, to
    /// check the search on a real Phoenix build:
    /// `cargo test -p ferrocord-ui fonts_in -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs a Phoenix executable"]
    fn fonts_in_an_executable() {
        let path = std::env::var("FERROCORD_FONT_EXE").expect("set FERROCORD_FONT_EXE");
        let bytes = std::fs::read(path).unwrap();
        let faces = find(&bytes);
        for face in &faces {
            println!(
                "{} {} {} {} bytes",
                face.family, face.subfamily, face.weight, face.len
            );
        }
        let (_, picked) = pick(faces.iter().map(|f| ((), f)), FAMILY, WEIGHT).expect("no gg sans");
        println!("picked {} {}", picked.family, picked.subfamily);
    }

    #[test]
    fn fonts_are_found_among_other_bytes_and_the_medium_one_picked() {
        let mut image = b"some code \x00\x01\x00\x00 not a font".to_vec();
        let mut starts = Vec::new();
        for (family, sub, weight, italic) in [
            ("gg sans", "Regular", 400, false),
            ("gg sans", "Medium Italic", 500, true),
            ("gg sans", "Medium", 500, false),
            ("Noto Sans", "Medium", 500, false),
        ] {
            starts.push(image.len());
            image.extend(font(family, sub, weight, italic));
            image.extend(b"padding");
        }
        let faces = find(&image);
        assert_eq!(faces.iter().map(|f| f.start).collect::<Vec<_>>(), starts);
        assert_eq!(
            faces[1].len,
            font("gg sans", "Medium Italic", 500, true).len()
        );
        let (_, picked) = pick(faces.iter().map(|f| ((), f)), FAMILY, WEIGHT).unwrap();
        assert_eq!(
            (
                picked.family.as_str(),
                picked.subfamily.as_str(),
                picked.weight
            ),
            ("gg sans", "Medium", 500)
        );
        assert!(pick(faces.iter().map(|f| ((), f)), "ABC Ginto", WEIGHT).is_none());
    }
}
