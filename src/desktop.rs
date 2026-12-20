use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use tiny_skia::{Pixmap, PixmapPaint, Transform};

use crate::config::Config;

#[derive(Debug, Clone)]
struct DesktopEntry {
    file_stem: String,
    name: String,
    icon: Option<String>,
    startup_wm_class: Option<String>,
    exec_bin: Option<String>,
}

pub struct DesktopIndex {
    entries: Vec<DesktopEntry>,
    icon_dirs: Vec<PathBuf>,
    icon_cache: HashMap<String, Option<Pixmap>>,
}

impl DesktopIndex {
    pub fn load() -> Self {
        let data_dirs = xdg_data_dirs();
        let mut entries = Vec::new();
        let mut seen_stems = std::collections::HashSet::new();

        for dir in &data_dirs {
            let apps_dir = dir.join("applications");
            collect_desktop_files(&apps_dir, &mut entries, &mut seen_stems);
        }

        let mut icon_dirs = Vec::new();
        if let Some(home) = std::env::var_os("HOME") {
            let home = PathBuf::from(home);
            icon_dirs.push(home.join(".local/share/icons"));
            icon_dirs.push(home.join(".icons"));
        }
        for dir in &data_dirs {
            icon_dirs.push(dir.join("icons"));
            icon_dirs.push(dir.join("pixmaps"));
        }

        Self {
            entries,
            icon_dirs,
            icon_cache: HashMap::new(),
        }
    }

    /// Resolve a clean human-readable app name and its rcmd shortcut key.
    pub fn resolve_name_and_key(
        &self,
        app_id: &str,
        title: &str,
        cfg: &Config,
    ) -> (String, char) {
        let name = if let Some(custom) = cfg.lookup_app_name(app_id) {
            custom.to_string()
        } else if let Some(entry) = self.find_entry(app_id) {
            entry.name.clone()
        } else {
            humanize_app_id(app_id, title)
        };

        let key = cfg
            .lookup_app_key(app_id)
            .or_else(|| first_alnum_upper(&name))
            .or_else(|| first_alnum_upper(app_id))
            .unwrap_or('?');

        (name, key)
    }

    /// Load and cache a square premultiplied RGBA icon Pixmap for `app_id`.
    pub fn resolve_icon(&mut self, app_id: &str, size: u32) -> Option<&Pixmap> {
        let cache_key = format!("{}@{}", app_id, size);
        if !self.icon_cache.contains_key(&cache_key) {
            let pixmap = self.load_icon_uncached(app_id, size);
            self.icon_cache.insert(cache_key.clone(), pixmap);
        }
        self.icon_cache.get(&cache_key).and_then(|v| v.as_ref())
    }

    pub fn inject_icon(&mut self, app_id: &str, size: u32, pixmap: Pixmap) {
        let cache_key = format!("{}@{}", app_id, size);
        self.icon_cache.insert(cache_key, Some(pixmap));
    }

    fn find_entry(&self, app_id: &str) -> Option<&DesktopEntry> {
        if app_id.is_empty() {
            return None;
        }
        let lower = app_id.to_ascii_lowercase();
        let stripped = lower.strip_suffix(".desktop").unwrap_or(&lower);

        // 1. Exact file stem match
        if let Some(e) = self.entries.iter().find(|e| e.file_stem == stripped) {
            return Some(e);
        }
        // 2. StartupWMClass match
        if let Some(e) = self.entries.iter().find(|e| {
            e.startup_wm_class
                .as_deref()
                .map(|c| c.eq_ignore_ascii_case(stripped))
                .unwrap_or(false)
        }) {
            return Some(e);
        }
        // 3. Exec binary basename match
        if let Some(e) = self.entries.iter().find(|e| {
            e.exec_bin
                .as_deref()
                .map(|b| b.eq_ignore_ascii_case(stripped))
                .unwrap_or(false)
        }) {
            return Some(e);
        }
        // 4. Reverse-DNS last segment match (e.g. com.mitchellh.ghostty -> ghostty)
        let last_seg = stripped.rsplit('.').next().unwrap_or(stripped);
        let base_seg = last_seg
            .trim_end_matches("-bundled")
            .trim_end_matches("-app")
            .trim_end_matches("-bin");
        if let Some(e) = self.entries.iter().find(|e| {
            let e_last = e.file_stem.rsplit('.').next().unwrap_or(&e.file_stem);
            e_last == last_seg
                || e_last == base_seg
                || e.name.eq_ignore_ascii_case(last_seg)
                || e.name.eq_ignore_ascii_case(base_seg)
        }) {
            return Some(e);
        }
        // 5. Prefix/token match (e.g. zen-beta -> zen)
        let first_tok = base_seg.split('-').next().unwrap_or(base_seg);
        if first_tok.len() >= 3 {
            if let Some(e) = self.entries.iter().find(|e| {
                e.file_stem == first_tok
                    || e.file_stem.starts_with(&format!("{first_tok}-"))
                    || e.name.to_ascii_lowercase() == first_tok
            }) {
                return Some(e);
            }
        }
        None
    }

    fn load_icon_uncached(&self, app_id: &str, size: u32) -> Option<Pixmap> {
        let mut candidates: Vec<String> = Vec::new();
        if let Some(entry) = self.find_entry(app_id) {
            if let Some(icon) = &entry.icon {
                candidates.push(icon.clone());
            }
        }
        if !app_id.is_empty() {
            candidates.push(app_id.to_string());
            let lower = app_id.to_ascii_lowercase();
            candidates.push(lower.clone());
            if let Some(last) = lower.rsplit('.').next() {
                candidates.push(last.to_string());
                let trimmed = last
                    .trim_end_matches("-bundled")
                    .trim_end_matches("-app");
                if trimmed != last {
                    candidates.push(trimmed.to_string());
                }
            }
        }

        for cand in candidates {
            if let Some(path) = self.find_icon_file(&cand) {
                if let Some(pm) = decode_icon_file(&path, size) {
                    return Some(pm);
                }
            }
        }
        None
    }

    fn find_icon_file(&self, icon_name: &str) -> Option<PathBuf> {
        let direct = Path::new(icon_name);
        if direct.is_absolute() && direct.is_file() {
            return Some(direct.to_path_buf());
        }

        let themes = ["hicolor", "Adwaita", "Papirus", "Papirus-Dark", "breeze"];
        let sizes = [
            "scalable/apps",
            "256x256/apps",
            "128x128/apps",
            "96x96/apps",
            "64x64/apps",
            "48x48/apps",
            "512x512/apps",
            "32x32/apps",
            "scalable/places",
            "48x48/places",
        ];
        let exts = ["svg", "png"];

        // First check direct files inside icon_dirs / pixmaps (e.g. ~/.local/share/icons/beeper.png)
        for base in &self.icon_dirs {
            if !base.exists() {
                continue;
            }
            for ext in exts {
                let p = base.join(format!("{icon_name}.{ext}"));
                if p.is_file() {
                    return Some(p);
                }
            }
        }

        // Check themed directories
        for base in &self.icon_dirs {
            if !base.exists() {
                continue;
            }
            for theme in themes {
                let tdir = base.join(theme);
                if !tdir.exists() {
                    continue;
                }
                for sz in sizes {
                    let sdir = tdir.join(sz);
                    if !sdir.exists() {
                        continue;
                    }
                    for ext in exts {
                        let p = sdir.join(format!("{icon_name}.{ext}"));
                        if p.is_file() {
                            return Some(p);
                        }
                    }
                }
            }
        }

        None
    }
}

fn xdg_data_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(data_home) = std::env::var_os("XDG_DATA_HOME") {
        dirs.push(PathBuf::from(data_home));
    } else if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        dirs.push(home.join(".local/share"));
        dirs.push(home.join(".nix-profile/share"));
    }
    if let Some(raw) = std::env::var_os("XDG_DATA_DIRS") {
        for p in std::env::split_paths(&raw) {
            if !dirs.contains(&p) {
                dirs.push(p);
            }
        }
    }
    for extra in [
        "/run/current-system/sw/share",
        "/usr/local/share",
        "/usr/share",
    ] {
        let p = PathBuf::from(extra);
        if !dirs.contains(&p) {
            dirs.push(p);
        }
    }
    dirs
}

fn collect_desktop_files(
    dir: &Path,
    out: &mut Vec<DesktopEntry>,
    seen: &mut std::collections::HashSet<String>,
) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_desktop_files(&path, out, seen);
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let stem_lower = stem.to_ascii_lowercase();
        if !seen.insert(stem_lower.clone()) {
            continue;
        }
        if let Some(parsed) = parse_desktop_file(&path, stem_lower) {
            out.push(parsed);
        }
    }
}

fn parse_desktop_file(path: &Path, file_stem: String) -> Option<DesktopEntry> {
    let content = fs::read_to_string(path).ok()?;
    let mut in_desktop_entry = false;
    let mut name = None;
    let mut icon = None;
    let mut wm_class = None;
    let mut exec_bin = None;

    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_desktop_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_desktop_entry {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        match k.trim() {
            "Name" if name.is_none() => name = Some(v.trim().to_string()),
            "Icon" if icon.is_none() => icon = Some(v.trim().to_string()),
            "StartupWMClass" if wm_class.is_none() => wm_class = Some(v.trim().to_string()),
            "Exec" if exec_bin.is_none() => {
                let first = v
                    .trim()
                    .split_whitespace()
                    .find(|tok| !tok.contains('=') && *tok != "env")
                    .unwrap_or("");
                let clean = first.trim_matches('"').trim_matches('\'');
                if let Some(bin) = Path::new(clean).file_name().and_then(|n| n.to_str()) {
                    exec_bin = Some(bin.to_string());
                }
            }
            _ => {}
        }
    }

    Some(DesktopEntry {
        file_stem,
        name: name?,
        icon,
        startup_wm_class: wm_class,
        exec_bin,
    })
}

pub fn humanize_app_id(app_id: &str, title: &str) -> String {
    if app_id.is_empty() {
        return if !title.is_empty() {
            title.to_string()
        } else {
            "Window".to_string()
        };
    }

    // Take last segment of reverse-DNS identifiers like `com.nousresearch.hermes-bundled`
    let raw = if app_id.contains('.') {
        app_id.rsplit('.').next().unwrap_or(app_id)
    } else {
        app_id
    };

    let cleaned = raw
        .strip_suffix("-bundled")
        .or_else(|| raw.strip_suffix("-app"))
        .or_else(|| raw.strip_suffix("-bin"))
        .or_else(|| raw.strip_suffix("-beta"))
        .unwrap_or(raw);

    let mut words = Vec::new();
    for part in cleaned.split(['-', '_']) {
        if part.is_empty() {
            continue;
        }
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            let mut w = String::new();
            w.extend(first.to_uppercase());
            w.push_str(chars.as_str());
            words.push(w);
        }
    }

    if words.is_empty() {
        app_id.to_string()
    } else {
        words.join(" ")
    }
}

pub fn first_alnum_upper(s: &str) -> Option<char> {
    s.chars()
        .find(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
}

fn decode_icon_file(path: &Path, size: u32) -> Option<Pixmap> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "svg" => decode_svg(path, size),
        "png" => decode_png(path, size),
        _ => None,
    }
}

fn decode_svg(path: &Path, size: u32) -> Option<Pixmap> {
    let data = fs::read(path).ok()?;
    let opt = resvg::usvg::Options::default();
    let tree = resvg::usvg::Tree::from_data(&data, &opt).ok()?;
    let mut pixmap = Pixmap::new(size, size)?;
    let tree_size = tree.size();
    let sx = size as f32 / tree_size.width().max(1.0);
    let sy = size as f32 / tree_size.height().max(1.0);
    let scale = sx.min(sy);
    let tx = (size as f32 - tree_size.width() * scale) * 0.5;
    let ty = (size as f32 - tree_size.height() * scale) * 0.5;
    let transform = Transform::from_scale(scale, scale).post_translate(tx, ty);
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    Some(pixmap)
}

fn decode_png(path: &Path, size: u32) -> Option<Pixmap> {
    let file = fs::File::open(path).ok()?;
    let mut decoder = png::Decoder::new(file);
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    let bytes = &buf[..info.buffer_size()];

    let mut src = Pixmap::new(info.width, info.height)?;
    let dst = src.data_mut();
    match info.color_type {
        png::ColorType::Rgba => {
            for (s, d) in bytes.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
                let a = s[3] as u16;
                d[0] = ((s[0] as u16 * a + 127) / 255) as u8;
                d[1] = ((s[1] as u16 * a + 127) / 255) as u8;
                d[2] = ((s[2] as u16 * a + 127) / 255) as u8;
                d[3] = s[3];
            }
        }
        png::ColorType::Rgb => {
            for (s, d) in bytes.chunks_exact(3).zip(dst.chunks_exact_mut(4)) {
                d[0] = s[0];
                d[1] = s[1];
                d[2] = s[2];
                d[3] = 255;
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for (s, d) in bytes.chunks_exact(2).zip(dst.chunks_exact_mut(4)) {
                let a = s[1] as u16;
                let g = ((s[0] as u16 * a + 127) / 255) as u8;
                d[0] = g;
                d[1] = g;
                d[2] = g;
                d[3] = s[1];
            }
        }
        png::ColorType::Grayscale => {
            for (&g, d) in bytes.iter().zip(dst.chunks_exact_mut(4)) {
                d[0] = g;
                d[1] = g;
                d[2] = g;
                d[3] = 255;
            }
        }
        png::ColorType::Indexed => return None,
    }

    if info.width == size && info.height == size {
        return Some(src);
    }

    let mut out = Pixmap::new(size, size)?;
    let sx = size as f32 / info.width as f32;
    let sy = size as f32 / info.height as f32;
    let scale = sx.min(sy);
    let tx = (size as f32 - info.width as f32 * scale) * 0.5;
    let ty = (size as f32 - info.height as f32 * scale) * 0.5;
    let mut paint = PixmapPaint::default();
    paint.quality = tiny_skia::FilterQuality::Bilinear;
    out.draw_pixmap(
        0,
        0,
        src.as_ref(),
        &paint,
        Transform::from_scale(scale, scale).post_translate(tx, ty),
        None,
    );
    Some(out)
}
