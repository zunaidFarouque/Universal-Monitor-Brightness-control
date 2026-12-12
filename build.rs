//! Embeds the Windows application manifest (Common Controls v6 + per-monitor
//! DPI awareness) and a multi-size sun icon (`16, 32, 48, 256` px) matching
//! `docs/images/icon.svg`.

use std::f32::consts::FRAC_PI_4;
use std::path::PathBuf;

fn main() {
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        embed_manifest::embed_manifest(embed_manifest::new_manifest("BrightnessTray")).expect("unable to embed manifest");

        let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
        let ico_path = out_dir.join("icon.ico");
        write_sun_ico(&ico_path, &[16, 32, 48, 256]).expect("unable to write icon.ico");

        let mut res = winresource::WindowsResource::new();
        res.set_icon(ico_path.to_str().unwrap());
        res.compile().expect("unable to compile icon resource");
    }
    println!("cargo:rerun-if-changed=build.rs");
}

fn sd_segment(x: f32, y: f32, ax: f32, ay: f32, bx: f32, by: f32, r: f32) -> f32 {
    let (px, py, dx, dy) = (x - ax, y - ay, bx - ax, by - ay);
    let t = ((px * dx + py * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
    (px - dx * t).hypot(py - dy * t) - r
}

fn sun_sd(x: f32, y: f32, size: f32) -> f32 {
    let mut d = x.hypot(y) - size * 0.19;
    let r_stroke = size * 0.0475;
    let r0 = size * 0.30;
    let r1 = size * 0.45;
    for k in 0..8 {
        let (sn, cs) = (k as f32 * FRAC_PI_4).sin_cos();
        d = d.min(sd_segment(x, y, cs * r0, sn * r0, cs * r1, sn * r1, r_stroke));
    }
    d
}

fn write_sun_ico(path: &std::path::Path, sizes: &[u32]) -> std::io::Result<()> {
    let mut images: Vec<(u32, Vec<u8>)> = Vec::with_capacity(sizes.len());
    for &sz in sizes {
        let mut dib = Vec::new();
        // BITMAPINFOHEADER (40 bytes); biHeight is 2*sz for XOR + AND masks in ICO
        dib.extend_from_slice(&40u32.to_le_bytes());
        dib.extend_from_slice(&(sz as i32).to_le_bytes());
        dib.extend_from_slice(&((sz * 2) as i32).to_le_bytes());
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&32u16.to_le_bytes());
        dib.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
        dib.extend_from_slice(&(sz * sz * 4).to_le_bytes());
        dib.extend_from_slice(&[0u8; 16]);

        let c = sz as f32 / 2.0;
        // BMP pixel rows are bottom-up
        for y_inv in 0..sz {
            let y = sz - 1 - y_inv;
            for x in 0..sz {
                let fx = x as f32 + 0.5;
                let fy = y as f32 + 0.5;
                let a = (0.5 - sun_sd(fx - c, fy - c, sz as f32)).clamp(0.0, 1.0);
                let g = ((fx + fy) / (2.0 * sz as f32)).clamp(0.0, 1.0);
                // Gradient #FFD66E -> #FF9F43
                let r = 255u8;
                let gr = (214.0 + g * (159.0 - 214.0)).round() as u8;
                let b = (110.0 + g * (67.0 - 110.0)).round() as u8;
                let alpha = (a * 255.0 + 0.5) as u8;
                dib.extend_from_slice(&[b, gr, r, alpha]);
            }
        }
        // 1-bpp AND mask (all zeros; alpha channel controls transparency)
        let mask_stride = ((sz + 31) / 32) * 4;
        dib.resize(dib.len() + (mask_stride * sz) as usize, 0);
        images.push((sz, dib));
    }

    let mut ico = Vec::new();
    ico.extend_from_slice(&0u16.to_le_bytes()); // reserved
    ico.extend_from_slice(&1u16.to_le_bytes()); // type = icon
    ico.extend_from_slice(&(images.len() as u16).to_le_bytes());

    let mut offset = 6u32 + 16u32 * images.len() as u32;
    for (sz, dib) in &images {
        let dim = if *sz >= 256 { 0u8 } else { *sz as u8 };
        ico.push(dim);
        ico.push(dim);
        ico.push(0); // color count
        ico.push(0); // reserved
        ico.extend_from_slice(&1u16.to_le_bytes()); // planes
        ico.extend_from_slice(&32u16.to_le_bytes()); // bpp
        ico.extend_from_slice(&(dib.len() as u32).to_le_bytes());
        ico.extend_from_slice(&offset.to_le_bytes());
        offset += dib.len() as u32;
    }
    for (_, dib) in images {
        ico.extend_from_slice(&dib);
    }
    std::fs::write(path, ico)
}
