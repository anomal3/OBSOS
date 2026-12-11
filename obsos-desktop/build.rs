//! Значок самого `obsos.exe` (проводник, ярлыки, панель задач). Ресурс `.res`
//! собирается здесь из PNG в `assets/icons` — без `rc.exe` и лишних крейтов:
//! link.exe и lld-link принимают `.res` как обычный вход.

use std::path::PathBuf;

const SIZES: [u32; 5] = [256, 128, 64, 32, 16];
const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let var = |name: &str| std::env::var(name).unwrap_or_default();
    if var("CARGO_CFG_TARGET_OS") != "windows" || var("CARGO_CFG_TARGET_ENV") != "msvc" {
        return;
    }
    let icons = PathBuf::from(var("CARGO_MANIFEST_DIR")).join("../assets/icons");

    // Файл ресурсов начинается с пустой записи.
    let mut res = Vec::new();
    entry(&mut res, 0, 0, &[]);
    // GRPICONDIR: что это значок и сколько в нём размеров.
    let mut group = Vec::new();
    for word in [0u16, 1, SIZES.len() as u16] {
        group.extend_from_slice(&word.to_le_bytes());
    }
    for (index, size) in SIZES.iter().enumerate() {
        let path = icons.join(format!("obsos-{size}.png"));
        println!("cargo:rerun-if-changed={}", path.display());
        let png = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let id = index as u16 + 1;
        // 256 записывается нулём.
        let side = (*size % 256) as u8;
        group.extend_from_slice(&[side, side, 0, 0]);
        group.extend_from_slice(&1u16.to_le_bytes());
        group.extend_from_slice(&32u16.to_le_bytes());
        group.extend_from_slice(&(png.len() as u32).to_le_bytes());
        group.extend_from_slice(&id.to_le_bytes());
        entry(&mut res, RT_ICON, id, &png);
    }
    entry(&mut res, RT_GROUP_ICON, 1, &group);

    let out = PathBuf::from(var("OUT_DIR")).join("obsos-icon.res");
    std::fs::write(&out, res).expect("не записан файл значка");
    println!("cargo:rustc-link-arg-bins={}", out.display());
}

/// Одна запись `.res`: заголовок с числовыми типом и именем, данные,
/// выравнивание на 4 байта.
fn entry(res: &mut Vec<u8>, kind: u16, name: u16, data: &[u8]) {
    let empty = kind == 0;
    res.extend_from_slice(&(data.len() as u32).to_le_bytes());
    res.extend_from_slice(&32u32.to_le_bytes());
    for value in [0xFFFF, kind, 0xFFFF, name] {
        res.extend_from_slice(&value.to_le_bytes());
    }
    res.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    res.extend_from_slice(&(if empty { 0u16 } else { 0x1030 }).to_le_bytes()); // MemoryFlags
    res.extend_from_slice(&(if empty { 0u16 } else { 0x0409 }).to_le_bytes()); // LanguageId
    res.extend_from_slice(&[0; 8]); // Version, Characteristics
    res.extend_from_slice(data);
    res.resize(res.len().next_multiple_of(4), 0);
}
