//! Replaces functions the main executable imports, by rewriting its slots
//! in the global offset table. Only calls the executable itself makes
//! change; the libraries it loads keep the real functions.

use std::ffi::{CStr, c_int, c_void};

use libc::{Elf64_Phdr, Elf64_Rela, Elf64_Sym, dl_phdr_info};

const DT_NULL: i64 = 0;
const DT_PLTRELSZ: i64 = 2;
const DT_STRTAB: i64 = 5;
const DT_SYMTAB: i64 = 6;
const DT_RELA: i64 = 7;
const DT_RELASZ: i64 = 8;
const DT_JMPREL: i64 = 23;

/// The relocation types that fill a slot with a function's address.
#[cfg(target_arch = "x86_64")]
const SLOTS: [u32; 3] = [1, 6, 7]; // 64, GLOB_DAT, JUMP_SLOT
#[cfg(target_arch = "aarch64")]
const SLOTS: [u32; 3] = [257, 1025, 1026]; // ABS64, GLOB_DAT, JUMP_SLOT

/// One loaded object: where it's mapped and its program headers.
#[derive(Clone, Copy)]
struct Image {
    base: usize,
    headers: &'static [Elf64_Phdr],
}

/// The main executable, which the loader lists first.
fn executable() -> Option<Image> {
    unsafe extern "C" fn first(info: *mut dl_phdr_info, _: usize, out: *mut c_void) -> c_int {
        // SAFETY: the loader passes a valid `info`, whose headers stay
        // mapped as long as the executable does; `out` is ours, from below.
        unsafe {
            let info = &*info;
            *out.cast::<Option<Image>>() = Some(Image {
                base: info.dlpi_addr as usize,
                headers: std::slice::from_raw_parts(info.dlpi_phdr, info.dlpi_phnum as usize),
            });
        }
        1
    }
    let mut found: Option<Image> = None;
    // SAFETY: the callback writes an `Option<Image>` through the pointer.
    unsafe { libc::dl_iterate_phdr(Some(first), (&raw mut found).cast()) };
    found
}

/// The executable's read-only data that isn't code, which stays mapped as
/// long as the process runs.
pub fn executable_data() -> Vec<&'static [u8]> {
    let Some(image) = executable() else {
        return Vec::new();
    };
    image
        .headers
        .iter()
        .filter(|h| h.p_type == libc::PT_LOAD && h.p_flags == libc::PF_R)
        // SAFETY: a loaded segment is mapped readable for its file size, and
        // nothing writes to it.
        .map(|h| unsafe {
            std::slice::from_raw_parts(
                (image.base + h.p_vaddr as usize) as *const u8,
                h.p_filesz as usize,
            )
        })
        .collect()
}

/// Points the executable's imports of the named functions at `hooks`. All of
/// them, or an error.
///
/// # Safety
/// Each replacement must have the signature of the function it replaces.
pub unsafe fn patch(hooks: &[(&CStr, *const c_void)]) -> Result<(), String> {
    let image = executable().ok_or("the executable isn't listed")?;
    let dynamic = image
        .headers
        .iter()
        .find(|h| h.p_type == libc::PT_DYNAMIC)
        .ok_or("the executable isn't dynamically linked")?;
    // SAFETY: the loader has relocated the executable by now, so its dynamic
    // section is well formed: tag and value pairs up to `DT_NULL`, whose
    // tables are mapped and as long as it says.
    unsafe {
        let mut entry = (image.base + dynamic.p_vaddr as usize) as *const [i64; 2];
        let (mut strings, mut symbols) = (0usize, 0usize);
        let (mut rela, mut rela_size) = (0usize, 0usize);
        let (mut plt, mut plt_size) = (0usize, 0usize);
        while (*entry)[0] != DT_NULL {
            let value = (*entry)[1] as usize;
            // glibc turns these into addresses; other loaders leave offsets.
            let address = if value < image.base {
                image.base + value
            } else {
                value
            };
            match (*entry)[0] {
                DT_STRTAB => strings = address,
                DT_SYMTAB => symbols = address,
                DT_RELA => rela = address,
                DT_RELASZ => rela_size = value,
                DT_JMPREL => plt = address,
                DT_PLTRELSZ => plt_size = value,
                _ => {}
            }
            entry = entry.add(1);
        }
        if strings == 0 || symbols == 0 {
            return Err("the executable has no symbol table".into());
        }
        let mut done = vec![0; hooks.len()];
        for (table, size) in [(rela, rela_size), (plt, plt_size)] {
            if table == 0 {
                continue;
            }
            let count = size / size_of::<Elf64_Rela>();
            for r in std::slice::from_raw_parts(table as *const Elf64_Rela, count) {
                let (symbol, kind) = ((r.r_info >> 32) as usize, r.r_info as u32);
                if symbol == 0 || r.r_addend != 0 || !SLOTS.contains(&kind) {
                    continue;
                }
                let symbol = &*(symbols as *const Elf64_Sym).add(symbol);
                let name = CStr::from_ptr((strings + symbol.st_name as usize) as *const _);
                if let Some(i) = hooks.iter().position(|(n, _)| *n == name) {
                    write_slot(image.base + r.r_offset as usize, hooks[i].1)?;
                    done[i] += 1;
                }
            }
        }
        match done.iter().position(|&n| n == 0) {
            Some(i) => Err(format!("the executable doesn't import {:?}", hooks[i].0)),
            None => Ok(()),
        }
    }
}

/// Writes one slot, which the loader has made read-only (RELRO), and makes
/// it read-only again.
unsafe fn write_slot(slot: usize, value: *const c_void) -> Result<(), String> {
    // SAFETY: `slot` is a pointer-sized, aligned slot in the executable's
    // data; whole pages of that change protection and back.
    unsafe {
        let size = libc::sysconf(libc::_SC_PAGESIZE) as usize;
        let page = (slot & !(size - 1)) as *mut c_void;
        if libc::mprotect(page, size, libc::PROT_READ | libc::PROT_WRITE) != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        (slot as *mut *const c_void).write_volatile(value);
        // Left writable if this fails, which only costs the hardening.
        libc::mprotect(page, size, libc::PROT_READ);
    }
    Ok(())
}
