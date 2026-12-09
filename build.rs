//! Build script for MeSaved.
//!
//! 1. Procedurally renders the app icon — a dark-slate shield with a faint
//!    globe grid, a cyan→emerald rim and an "MS" monogram — in pure Rust
//!    (supersampled vector rasterizer, no fonts or image assets needed).
//! 2. Writes `assets/mesaved.png` (256 px) and `assets/mesaved.ico`
//!    (16–256 px, PNG-compressed entries) plus copies in `OUT_DIR` that the
//!    binary embeds for its window icon / helper extension.
//! 3. On Windows targets, compiles a resource script with `winres`: the icon
//!    (resource id 1), version information and a Windows 11 application
//!    manifest (PerMonitorV2 DPI awareness, Common Controls v6).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const ICO_SIZES: [u32; 9] = [16, 20, 24, 32, 40, 48, 64, 128, 256];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/app.manifest");

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let assets = manifest_dir.join("assets");
    fs::create_dir_all(&assets).expect("create assets dir");

    // ---- icon generation -------------------------------------------------
    let mut frames: Vec<(u32, Vec<u8>)> = Vec::new();
    for &size in &ICO_SIZES {
        let rgba = render_icon(size);
        frames.push((size, encode_png(size, &rgba)));
    }
    let png_for = |s: u32| frames.iter().find(|(z, _)| *z == s).unwrap().1.clone();
    let ico = encode_ico(&frames);

    write_if_changed(&assets.join("mesaved.png"), &png_for(256));
    write_if_changed(&assets.join("mesaved.ico"), &ico);
    write_if_changed(&out_dir.join("mesaved_256.png"), &png_for(256));
    write_if_changed(&out_dir.join("mesaved_128.png"), &png_for(128));
    let ico_out = out_dir.join("mesaved.ico");
    write_if_changed(&ico_out, &ico);

    // ---- Windows resources -------------------------------------------------
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_windows_resources(&manifest_dir, &out_dir, &ico_out);
    }
}

fn write_if_changed(path: &Path, bytes: &[u8]) {
    if fs::read(path).ok().as_deref() != Some(bytes) {
        fs::write(path, bytes).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
    }
}

fn embed_windows_resources(manifest_dir: &Path, out_dir: &Path, ico: &Path) {
    let mut res = winres::WindowsResource::new();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_env == "gnu" && !cfg!(windows) {
        // Cross-compiling from Linux/macOS with the MinGW-w64 toolchain.
        let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_else(|_| "x86_64".into());
        let prefix = if arch == "x86" { "i686-w64-mingw32" } else { "x86_64-w64-mingw32" };
        res.set_windres_path(&format!("{prefix}-windres"));
        res.set_ar_path(&format!("{prefix}-ar"));
    }
    let manifest = fs::read_to_string(manifest_dir.join("assets").join("app.manifest")).expect("assets/app.manifest");
    let version = env::var("CARGO_PKG_VERSION").unwrap();
    res.set_icon_with_id(ico.to_str().expect("utf-8 OUT_DIR"), "1")
        .set_manifest(&manifest)
        .set("ProductName", "MeSaved")
        .set("FileDescription", "MeSaved - Localization & Geo-QA Browser Manager")
        .set("CompanyName", "MeSaved")
        .set("LegalCopyright", "Copyright (c) MeSaved contributors. MIT License.")
        .set("OriginalFilename", "MeSaved.exe")
        .set("InternalName", "MeSaved")
        .set("ProductVersion", &version)
        .set("FileVersion", &version);
    if let Err(e) = res.compile() {
        panic!(
            "failed to compile Windows resources ({e}). On MSVC install the Windows 10/11 SDK (rc.exe); \
             when cross-compiling install MinGW-w64 (x86_64-w64-mingw32-windres)."
        );
    }
    if target_env == "gnu" {
        // A static archive member with no referenced symbols can be dropped by
        // the GNU linker; link the resource object directly so the icon and
        // manifest always end up in MeSaved.exe.
        println!("cargo:rustc-link-arg-bins={}", out_dir.join("resource.o").display());
    }
}

// ===========================================================================
// Icon rasterizer
// ===========================================================================

#[derive(Clone, Copy)]
struct Rgba(f32, f32, f32, f32); // straight alpha, 0..1

impl Rgba {
    fn hex(h: u32, a: f32) -> Rgba {
        Rgba(((h >> 16) & 0xff) as f32 / 255.0, ((h >> 8) & 0xff) as f32 / 255.0, (h & 0xff) as f32 / 255.0, a)
    }
    fn lerp(a: Rgba, b: Rgba, t: f32) -> Rgba {
        let t = t.clamp(0.0, 1.0);
        Rgba(a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t, a.2 + (b.2 - a.2) * t, a.3 + (b.3 - a.3) * t)
    }
}

/// Premultiplied accumulator.
#[derive(Clone, Copy, Default)]
struct Pm(f32, f32, f32, f32);

impl Pm {
    fn over(self, c: Rgba) -> Pm {
        let a = c.3;
        Pm(c.0 * a + self.0 * (1.0 - a), c.1 * a + self.1 * (1.0 - a), c.2 * a + self.2 * (1.0 - a), a + self.3 * (1.0 - a))
    }
}

struct Seg {
    ax: f32,
    ay: f32,
    bx: f32,
    by: f32,
}

fn seg_dist(px: f32, py: f32, s: &Seg) -> f32 {
    let (vx, vy) = (s.bx - s.ax, s.by - s.ay);
    let (wx, wy) = (px - s.ax, py - s.ay);
    let l2 = vx * vx + vy * vy;
    let t = if l2 > 0.0 { ((wx * vx + wy * vy) / l2).clamp(0.0, 1.0) } else { 0.0 };
    let (dx, dy) = (wx - t * vx, wy - t * vy);
    (dx * dx + dy * dy).sqrt()
}

fn polyline(points: &[(f32, f32)]) -> Vec<Seg> {
    points.windows(2).map(|w| Seg { ax: w[0].0, ay: w[0].1, bx: w[1].0, by: w[1].1 }).collect()
}

fn arc(cx: f32, cy: f32, r: f32, from_deg: f32, to_deg: f32, steps: usize) -> Vec<(f32, f32)> {
    (0..=steps)
        .map(|i| {
            let a = (from_deg + (to_deg - from_deg) * i as f32 / steps as f32).to_radians();
            (cx + r * a.cos(), cy + r * a.sin())
        })
        .collect()
}

/// Is (x, y) inside the shield shrunk by `inset`?
fn in_shield(x: f32, y: f32, inset: f32) -> bool {
    let (w, y0, y1, yb, r) = (0.40 - inset, 0.07 + inset, 0.46, 0.95 - inset * 1.6, (0.10 - inset).max(0.02));
    if y < y0 || y > yb {
        return false;
    }
    let dx = (x - 0.5).abs();
    let limit = if y < y0 + r {
        let dy = y0 + r - y;
        w - r + (r * r - dy * dy).max(0.0).sqrt()
    } else if y <= y1 {
        w
    } else {
        let t = (y - y1) / (yb - y1);
        w * (t * std::f32::consts::FRAC_PI_2).cos()
    };
    dx <= limit
}

fn render_icon(size: u32) -> Vec<u8> {
    let small = size <= 32;
    let ss = if size <= 64 { 6 } else { 4 }; // supersampling grid per axis
    let rim = if small { 0.055 } else { 0.034 };
    let stroke = if small { 0.085 } else { 0.062 };
    let line = 0.011;

    // Monogram geometry ("M" + "S"), normalized coordinates.
    let mut letters = polyline(&[(0.295, 0.605), (0.295, 0.370), (0.385, 0.505), (0.475, 0.370), (0.475, 0.605)]);
    let (scx, r, top_cy, bot_cy) = (0.625, 0.058, 0.428, 0.544);
    let mut s_pts = arc(scx, top_cy, r, -15.0, -270.0, 40);
    s_pts.extend(arc(scx, bot_cy, r, -90.0, 165.0, 40).into_iter().skip(1));
    letters.extend(polyline(&s_pts));

    let slate_top = Rgba::hex(0x1e293b, 1.0);
    let slate_bot = Rgba::hex(0x0b1220, 1.0);
    let cyan = Rgba::hex(0x22d3ee, 1.0);
    let emerald = Rgba::hex(0x10b981, 1.0);
    let ink_top = Rgba::hex(0xf0fdff, 1.0);
    let ink_bot = Rgba::hex(0x67e8f9, 1.0);
    let (gcx, gcy, gr) = (0.5, 0.475, 0.255);

    let mut out = vec![0u8; (size * size * 4) as usize];
    for py in 0..size {
        for px in 0..size {
            let mut acc = Pm::default();
            for sy in 0..ss {
                for sx in 0..ss {
                    let x = (px as f32 + (sx as f32 + 0.5) / ss as f32) / size as f32;
                    let y = (py as f32 + (sy as f32 + 0.5) / ss as f32) / size as f32;
                    let mut c = Pm::default();
                    if in_shield(x, y, 0.0) {
                        // Body
                        c = c.over(Rgba::lerp(slate_top, slate_bot, (y - 0.07) / 0.88));
                        // Globe grid
                        if !small {
                            let (dx, dy) = (x - gcx, y - gcy);
                            let d = (dx * dx + dy * dy).sqrt();
                            let mut on = (d - gr).abs() < line * 0.5;
                            if d < gr {
                                on |= dy.abs() < line * 0.5;
                                on |= (dy - gr * 0.5).abs() < line * 0.5 || (dy + gr * 0.5).abs() < line * 0.5;
                                for k in [0.42f32, 0.80] {
                                    let e = ((dx / (gr * k)).powi(2) + (dy / gr).powi(2)).sqrt();
                                    on |= (e - 1.0).abs() * gr * k < line * 0.5;
                                }
                            }
                            if on {
                                c = c.over(Rgba(cyan.0, cyan.1, cyan.2, 0.26));
                            }
                        }
                        // Rim
                        if !in_shield(x, y, rim) {
                            let t = ((x - 0.1) + (y - 0.07)) / 1.6;
                            c = c.over(Rgba::lerp(cyan, emerald, t));
                        } else if !in_shield(x, y, rim + 0.012) {
                            c = c.over(Rgba(0.0, 0.0, 0.0, 0.35)); // inner shadow line
                        }
                        // Monogram
                        if letters.iter().any(|s| seg_dist(x, y, s) <= stroke * 0.5) {
                            c = c.over(Rgba::lerp(ink_top, ink_bot, (y - 0.36) / 0.26));
                        }
                    }
                    acc.0 += c.0;
                    acc.1 += c.1;
                    acc.2 += c.2;
                    acc.3 += c.3;
                }
            }
            let n = (ss * ss) as f32;
            let a = acc.3 / n;
            let i = ((py * size + px) * 4) as usize;
            if a > 0.0 {
                out[i] = ((acc.0 / n / a) * 255.0).round().clamp(0.0, 255.0) as u8;
                out[i + 1] = ((acc.1 / n / a) * 255.0).round().clamp(0.0, 255.0) as u8;
                out[i + 2] = ((acc.2 / n / a) * 255.0).round().clamp(0.0, 255.0) as u8;
                out[i + 3] = (a * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}

fn encode_png(size: u32, rgba: &[u8]) -> Vec<u8> {
    let mut buf = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut buf, size, size);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Best);
        let mut w = enc.write_header().expect("png header");
        w.write_image_data(rgba).expect("png data");
    }
    buf
}

/// ICO container with PNG-compressed images (supported since Windows Vista).
fn encode_ico(frames: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // type: icon
    out.extend_from_slice(&(frames.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * frames.len() as u32;
    for (size, data) in frames {
        let dim = if *size >= 256 { 0u8 } else { *size as u8 };
        out.push(dim); // width
        out.push(dim); // height
        out.push(0); // palette colours
        out.push(0); // reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bpp
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += data.len() as u32;
    }
    for (_, data) in frames {
        out.extend_from_slice(data);
    }
    out
}
