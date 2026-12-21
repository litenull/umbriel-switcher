use std::collections::HashMap;
use std::fs;
use std::path::Path;

use cosmic_text::{
    Attrs, Buffer, Color as TextColor, Family, FontSystem, Metrics, Shaping, SwashCache, Weight,
    Wrap,
};
use tiny_skia::{
    Color, FillRule, FilterQuality, GradientStop, LinearGradient, Mask, Paint, Path as SkPath,
    PathBuilder, Pixmap, PixmapPaint, Point, Rect, SpreadMode, Stroke, Transform,
};

use crate::config::Config;
use crate::desktop::DesktopIndex;
use crate::render::{Renderer, Thumbnail};
use crate::switcher::{SwitcherState, WindowItem};

const CANVAS_W: u32 = 1280;
const CANVAS_H: u32 = 800;
const WIN_W: u32 = 1120;
const WIN_H: u32 = 670;

struct DummyApp {
    id: &'static str,
    app_id: &'static str,
    app_name: &'static str,
    title: &'static str,
    shortcut: char,
    ws_idx: i32,
    ws_label: &'static str,
    accent: Color,
    window_pixmap: Pixmap,
}

struct TextPainter {
    fs: FontSystem,
    cache: SwashCache,
}

impl TextPainter {
    fn new() -> Self {
        Self {
            fs: FontSystem::new(),
            cache: SwashCache::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw(
        &mut self,
        pm: &mut Pixmap,
        text: &str,
        x: f32,
        y: f32,
        max_w: f32,
        size: f32,
        weight: Weight,
        mono: bool,
        color: TextColor,
    ) {
        let mut buf = Buffer::new(&mut self.fs, Metrics::new(size, size * 1.35));
        buf.set_wrap(&mut self.fs, Wrap::None);
        buf.set_size(&mut self.fs, Some(max_w), Some(size * 1.6));
        let fam = if mono {
            Family::Monospace
        } else {
            Family::Name("Inter")
        };
        let attrs = Attrs::new().family(fam).weight(weight).color(color);
        buf.set_text(&mut self.fs, text, attrs, Shaping::Advanced);
        buf.shape_until_scroll(&mut self.fs, false);
        let pm_w = pm.width() as i32;
        let pm_h = pm.height() as i32;
        let max_x = (x + max_w).ceil() as i32;
        let data = pm.data_mut();
        buf.draw(
            &mut self.fs,
            &mut self.cache,
            TextColor::rgba(255, 255, 255, 255),
            |gx, gy, _, _, c| {
                let px = x.round() as i32 + gx;
                let py = y.round() as i32 + gy;
                if px < 0 || py < 0 || px >= pm_w || py >= pm_h || px >= max_x {
                    return;
                }
                let a = c.a() as u32;
                if a == 0 {
                    return;
                }
                let idx = ((py * pm_w + px) * 4) as usize;
                let sr = (c.r() as u32 * a + 127) / 255;
                let sg = (c.g() as u32 * a + 127) / 255;
                let sb = (c.b() as u32 * a + 127) / 255;
                let inv = 255 - a;
                data[idx] = (sr + (data[idx] as u32 * inv + 127) / 255).min(255) as u8;
                data[idx + 1] = (sg + (data[idx + 1] as u32 * inv + 127) / 255).min(255) as u8;
                data[idx + 2] = (sb + (data[idx + 2] as u32 * inv + 127) / 255).min(255) as u8;
                data[idx + 3] = (a + (data[idx + 3] as u32 * inv + 127) / 255).min(255) as u8;
            },
        );
    }

    fn measure(&mut self, text: &str, size: f32, weight: Weight) -> f32 {
        let mut buf = Buffer::new(&mut self.fs, Metrics::new(size, size * 1.3));
        buf.set_wrap(&mut self.fs, Wrap::None);
        let attrs = Attrs::new().family(Family::Name("Inter")).weight(weight);
        buf.set_text(&mut self.fs, text, attrs, Shaping::Advanced);
        buf.shape_until_scroll(&mut self.fs, false);
        buf.layout_runs()
            .map(|r| r.line_w)
            .fold(0.0_f32, f32::max)
    }
}

pub fn render_demo_frames(out_dir: &Path) -> Result<(), String> {
    fs::create_dir_all(out_dir).map_err(|e| format!("create {}: {e}", out_dir.display()))?;

    let mut tp = TextPainter::new();
    let wallpaper = build_wallpaper(CANVAS_W, CANVAS_H);
    let apps = build_dummy_apps(&mut tp);

    let mut desktop = DesktopIndex::load();
    let mut thumbs: HashMap<String, Thumbnail> = HashMap::new();
    for app in &apps {
        // Inject crisp custom dummy icons at 26px (scale 1) and 52px (scale 2)
        desktop.inject_icon(app.app_id, 26, build_app_icon(app.shortcut, app.accent, 26));
        desktop.inject_icon(app.app_id, 52, build_app_icon(app.shortcut, app.accent, 52));
        // Downscaled live preview thumbnail for the HUD
        let thumb = downscale_pixmap(&app.window_pixmap, 560);
        thumbs.insert(app.id.to_string(), Thumbnail::new(thumb, 1));
    }

    let mut renderer = Renderer::new();
    let cfg = Config {
        max_columns: 3,
        ..Config::default()
    };

    // Storyboard at 20 fps (~8.6s seamless loop, 172 frames)
    // App indices: 0=Browser(B), 1=Code(C), 2=Files(F), 3=Slack(S), 4=Spotify(S), 5=Terminal(T)
    struct Segment {
        frames: usize,
        active_app: usize,
        hud_mode: HudMode,
        select_letter: Option<char>,
        select_cycle: usize,
        key_hint: Option<&'static str>,
    }

    #[derive(Clone, Copy)]
    enum HudMode {
        Hidden,
        FadeIn,
        Open,
        FadeOut,
    }

    let segments = [
        // 1. Start on Terminal, press & hold CMD
        Segment { frames: 14, active_app: 5, hud_mode: HudMode::Hidden, select_letter: None, select_cycle: 0, key_hint: None },
        Segment { frames: 6, active_app: 5, hud_mode: HudMode::Hidden, select_letter: None, select_cycle: 0, key_hint: Some("Hold  ⌘") },
        // 2. HUD pops in smoothly
        Segment { frames: 4, active_app: 5, hud_mode: HudMode::FadeIn, select_letter: None, select_cycle: 0, key_hint: Some("Hold  ⌘") },
        Segment { frames: 12, active_app: 5, hud_mode: HudMode::Open, select_letter: None, select_cycle: 0, key_hint: Some("Hold  ⌘") },
        // 3. Press 'S' -> selects Slack (S · 1/2)
        Segment { frames: 18, active_app: 5, hud_mode: HudMode::Open, select_letter: Some('S'), select_cycle: 1, key_hint: Some("⌘  +  S   (Slack 1/2)") },
        // 4. Press 'S' again -> cycles to Spotify (S · 2/2)
        Segment { frames: 18, active_app: 5, hud_mode: HudMode::Open, select_letter: Some('S'), select_cycle: 2, key_hint: Some("⌘  +  S   (cycle → Spotify 2/2)") },
        // 5. Release CMD -> switches to Spotify!
        Segment { frames: 3, active_app: 4, hud_mode: HudMode::FadeOut, select_letter: Some('S'), select_cycle: 2, key_hint: Some("Release  ⌘") },
        Segment { frames: 18, active_app: 4, hud_mode: HudMode::Hidden, select_letter: None, select_cycle: 0, key_hint: None },
        // 6. Tap + Hold CMD (instant bounce!)
        Segment { frames: 4, active_app: 4, hud_mode: HudMode::FadeIn, select_letter: None, select_cycle: 0, key_hint: Some("Tap + Hold  ⌘   (instant)") },
        Segment { frames: 10, active_app: 4, hud_mode: HudMode::Open, select_letter: None, select_cycle: 0, key_hint: Some("Tap + Hold  ⌘   (instant)") },
        // 7. Press 'C' -> selects Code
        Segment { frames: 18, active_app: 4, hud_mode: HudMode::Open, select_letter: Some('C'), select_cycle: 1, key_hint: Some("⌘  +  C   (Code)") },
        // 8. Release CMD -> switches to Code!
        Segment { frames: 3, active_app: 1, hud_mode: HudMode::FadeOut, select_letter: Some('C'), select_cycle: 1, key_hint: Some("Release  ⌘") },
        Segment { frames: 18, active_app: 1, hud_mode: HudMode::Hidden, select_letter: None, select_cycle: 0, key_hint: None },
        // 9. Hold CMD -> press 'T' -> back to Terminal for seamless loop!
        Segment { frames: 4, active_app: 1, hud_mode: HudMode::FadeIn, select_letter: None, select_cycle: 0, key_hint: Some("Hold  ⌘") },
        Segment { frames: 14, active_app: 1, hud_mode: HudMode::Open, select_letter: Some('T'), select_cycle: 1, key_hint: Some("⌘  +  T   (Terminal)") },
        Segment { frames: 3, active_app: 5, hud_mode: HudMode::FadeOut, select_letter: Some('T'), select_cycle: 1, key_hint: Some("Release  ⌘") },
        Segment { frames: 8, active_app: 5, hud_mode: HudMode::Hidden, select_letter: None, select_cycle: 0, key_hint: None },
    ];

    let mut frame_no = 0usize;
    let mut hud_cache: HashMap<(usize, Option<char>, usize), Pixmap> = HashMap::new();

    for seg in &segments {
        for f in 0..seg.frames {
            frame_no += 1;
            let mut canvas = wallpaper.clone();

            // Draw top desktop status bar
            draw_top_bar(&mut canvas, &mut tp, apps[seg.active_app].ws_idx, apps[seg.active_app].app_name);

            // Draw the currently active dummy window centered cleanly on the desktop
            let win_x = ((CANVAS_W - WIN_W) / 2) as f32;
            let win_y = 54.0_f32;
            draw_shadow_and_window(&mut canvas, &apps[seg.active_app].window_pixmap, win_x, win_y);

            // Compute HUD alpha & scale animation
            let (alpha, pop_scale) = match seg.hud_mode {
                HudMode::Hidden => (0.0_f32, 1.0_f32),
                HudMode::Open => (1.0_f32, 1.0_f32),
                HudMode::FadeIn => {
                    let t = (f + 1) as f32 / seg.frames as f32;
                    let ease = 1.0 - (1.0 - t).powi(3);
                    (ease, 0.94 + 0.06 * ease)
                }
                HudMode::FadeOut => {
                    let t = 1.0 - (f + 1) as f32 / seg.frames as f32;
                    (t.max(0.0), 0.96 + 0.04 * t.max(0.0))
                }
            };

            if alpha > 0.01 {
                // Dim behind HUD (matching Umbriel dim_behind = 0.25)
                let mut dim = Paint::default();
                dim.set_color(Color::from_rgba8(6, 7, 11, (alpha * 110.0) as u8));
                canvas.fill_rect(
                    Rect::from_xywh(0.0, 0.0, CANVAS_W as f32, CANVAS_H as f32).unwrap(),
                    &dim,
                    Transform::identity(),
                    None,
                );

                // Render or fetch cached real `umbriel-switcher` HUD!
                let key = (seg.active_app, seg.select_letter, seg.select_cycle);
                let hud_pm = hud_cache.entry(key).or_insert_with(|| {
                    let items: Vec<WindowItem> = apps
                        .iter()
                        .enumerate()
                        .map(|(i, a)| WindowItem {
                            id: a.id.into(),
                            app_id: a.app_id.into(),
                            app_name: a.app_name.into(),
                            title: a.title.into(),
                            shortcut: a.shortcut,
                            workspace_index: a.ws_idx,
                            workspace_label: a.ws_label.into(),
                            output: "eDP-1".into(),
                            active: i == seg.active_app,
                            column: i as i32,
                            row: 0,
                            width: WIN_W as i32,
                            height: WIN_H as i32,
                        })
                        .collect();
                    let mut st = SwitcherState::new_from_items(items);
                    if let Some(ch) = seg.select_letter {
                        for _ in 0..seg.select_cycle {
                            st.press_char(ch);
                        }
                    }
                    let layout = renderer.compute_layout(st.items.len(), CANVAS_W, CANVAS_H - 90, &cfg);
                    renderer.render(&st, &layout, &thumbs, &mut desktop, None, 1, &cfg)
                });

                let hw = hud_pm.width() as f32 * pop_scale;
                let hh = hud_pm.height() as f32 * pop_scale;
                let hx = (CANVAS_W as f32 - hw) * 0.5;
                let hy = (CANVAS_H as f32 - hh) * 0.5 - 8.0;

                // Soft drop shadow behind HUD
                let sh_path = rrect(hx + 4.0, hy + 12.0, hw - 8.0, hh, 20.0);
                let mut sh_paint = Paint::default();
                sh_paint.anti_alias = true;
                sh_paint.set_color(Color::from_rgba8(0, 0, 0, (alpha * 130.0) as u8));
                canvas.fill_path(&sh_path, &sh_paint, FillRule::Winding, Transform::identity(), None);

                let mut pp = PixmapPaint::default();
                pp.opacity = alpha;
                pp.quality = FilterQuality::Bilinear;
                canvas.draw_pixmap(
                    0,
                    0,
                    hud_pm.as_ref(),
                    &pp,
                    Transform::from_scale(pop_scale, pop_scale).post_translate(hx, hy),
                    None,
                );
            }

            // KeyCastr-style keystroke pill at bottom center
            if let Some(hint) = seg.key_hint {
                draw_key_overlay(&mut canvas, &mut tp, hint);
            }

            let path = out_dir.join(format!("frame_{frame_no:04}.png"));
            canvas
                .save_png(&path)
                .map_err(|e| format!("save {}: {e}", path.display()))?;
        }
    }

    eprintln!(
        "umbriel-switcher: rendered {frame_no} demo frames ({CANVAS_W}x{CANVAS_H}) to {}",
        out_dir.display()
    );
    Ok(())
}

fn build_wallpaper(w: u32, h: u32) -> Pixmap {
    let mut pm = Pixmap::new(w, h).unwrap();
    let grad = LinearGradient::new(
        Point::from_xy(0.0, 0.0),
        Point::from_xy(w as f32, h as f32),
        vec![
            GradientStop::new(0.0, Color::from_rgba8(15, 19, 32, 255)),
            GradientStop::new(0.48, Color::from_rgba8(24, 21, 38, 255)),
            GradientStop::new(1.0, Color::from_rgba8(14, 24, 34, 255)),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    )
    .unwrap();
    let mut p = Paint::default();
    p.shader = grad;
    pm.fill_rect(Rect::from_xywh(0.0, 0.0, w as f32, h as f32).unwrap(), &p, Transform::identity(), None);

    // Subtle soft glowing aurora blobs
    for (cx, cy, r, col) in [
        (260.0, 180.0, 340.0, Color::from_rgba8(59, 130, 246, 36)),
        (1040.0, 620.0, 380.0, Color::from_rgba8(168, 85, 247, 32)),
        (980.0, 150.0, 280.0, Color::from_rgba8(20, 184, 166, 26)),
    ] {
        for step in (1..=6).rev() {
            let rad = r * (step as f32 / 6.0);
            let mut bp = Paint::default();
            bp.anti_alias = true;
            let mut c = col;
            c.set_alpha(col.alpha() * 0.28);
            bp.set_color(c);
            if let Some(circle) = PathBuilder::from_circle(cx, cy, rad) {
                pm.fill_path(&circle, &bp, FillRule::Winding, Transform::identity(), None);
            }
        }
    }
    pm
}

fn draw_top_bar(pm: &mut Pixmap, tp: &mut TextPainter, active_ws: i32, active_app: &str) {
    let mut bg = Paint::default();
    bg.set_color(Color::from_rgba8(16, 17, 22, 215));
    pm.fill_rect(Rect::from_xywh(0.0, 0.0, CANVAS_W as f32, 34.0).unwrap(), &bg, Transform::identity(), None);

    // Workspace pills
    for ws in 1..=3 {
        let x = 16.0 + (ws - 1) as f32 * 34.0;
        let path = rrect(x, 7.0, 26.0, 20.0, 6.0);
        let mut p = Paint::default();
        p.anti_alias = true;
        p.set_color(if ws == active_ws {
            Color::from_rgba8(76, 154, 255, 220)
        } else {
            Color::from_rgba8(255, 255, 255, 20)
        });
        pm.fill_path(&path, &p, FillRule::Winding, Transform::identity(), None);
        tp.draw(
            pm,
            &ws.to_string(),
            x + 9.0,
            10.0,
            20.0,
            11.0,
            Weight::BOLD,
            false,
            if ws == active_ws {
                TextColor::rgba(11, 15, 24, 255)
            } else {
                TextColor::rgba(180, 188, 204, 230)
            },
        );
    }

    // Center active app title
    let tw = tp.measure(active_app, 12.0, Weight::SEMIBOLD);
    tp.draw(
        pm,
        active_app,
        (CANVAS_W as f32 - tw) * 0.5,
        9.5,
        240.0,
        12.0,
        Weight::SEMIBOLD,
        false,
        TextColor::rgba(226, 232, 240, 235),
    );

    // Right status clock
    tp.draw(
        pm,
        "umbriel  ·  12:30",
        CANVAS_W as f32 - 122.0,
        10.0,
        115.0,
        11.5,
        Weight::MEDIUM,
        false,
        TextColor::rgba(180, 188, 204, 220),
    );
}

fn draw_shadow_and_window(canvas: &mut Pixmap, win: &Pixmap, x: f32, y: f32) {
    let sh = rrect(x + 6.0, y + 14.0, win.width() as f32 - 12.0, win.height() as f32, 14.0);
    let mut sp = Paint::default();
    sp.anti_alias = true;
    sp.set_color(Color::from_rgba8(0, 0, 0, 110));
    canvas.fill_path(&sh, &sp, FillRule::Winding, Transform::identity(), None);

    let pp = PixmapPaint::default();
    canvas.draw_pixmap(x as i32, y as i32, win.as_ref(), &pp, Transform::identity(), None);
}

fn draw_key_overlay(pm: &mut Pixmap, tp: &mut TextPainter, text: &str) {
    let font = 15.0_f32;
    let tw = tp.measure(text, font, Weight::SEMIBOLD);
    let pw = tw + 38.0;
    let ph = 38.0;
    let px = (CANVAS_W as f32 - pw) * 0.5;
    let py = CANVAS_H as f32 - ph - 20.0;

    let path = rrect(px, py, pw, ph, 19.0);
    let mut bg = Paint::default();
    bg.anti_alias = true;
    bg.set_color(Color::from_rgba8(15, 17, 24, 242));
    pm.fill_path(&path, &bg, FillRule::Winding, Transform::identity(), None);

    let mut rim = Paint::default();
    rim.anti_alias = true;
    rim.set_color(Color::from_rgba8(96, 165, 250, 210));
    let mut st = Stroke::default();
    st.width = 1.5;
    pm.stroke_path(&path, &rim, &st, Transform::identity(), None);

    tp.draw(
        pm,
        text,
        px + 19.0,
        py + 9.0,
        pw,
        font,
        Weight::SEMIBOLD,
        false,
        TextColor::rgba(243, 246, 252, 255),
    );
}

fn build_app_icon(letter: char, accent: Color, size: u32) -> Pixmap {
    let mut pm = Pixmap::new(size, size).unwrap();
    let s = size as f32;
    let path = rrect(0.0, 0.0, s, s, s * 0.24);
    let mut p = Paint::default();
    p.anti_alias = true;
    p.set_color(accent);
    pm.fill_path(&path, &p, FillRule::Winding, Transform::identity(), None);

    // Inner subtle top highlight
    let hl = rrect(s * 0.08, s * 0.08, s * 0.84, s * 0.42, s * 0.18);
    let mut hp = Paint::default();
    hp.anti_alias = true;
    hp.set_color(Color::from_rgba8(255, 255, 255, 36));
    pm.fill_path(&hl, &hp, FillRule::Winding, Transform::identity(), None);

    // Crisp white glyph inside icon
    let mut tp = TextPainter::new();
    let txt = letter.to_string();
    let fs = s * 0.56;
    let tw = tp.measure(&txt, fs, Weight::BOLD);
    tp.draw(
        &mut pm,
        &txt,
        (s - tw) * 0.5,
        s * 0.16,
        s,
        fs,
        Weight::BOLD,
        false,
        TextColor::rgba(255, 255, 255, 250),
    );
    pm
}

fn new_window_frame(tp: &mut TextPainter, title: &str, body_bg: Color) -> Pixmap {
    let mut pm = Pixmap::new(WIN_W, WIN_H).unwrap();
    let w = WIN_W as f32;
    let h = WIN_H as f32;
    let clip_path = rrect(0.0, 0.0, w, h, 12.0);
    let mut mask = Mask::new(WIN_W, WIN_H).unwrap();
    mask.fill_path(&clip_path, FillRule::Winding, true, Transform::identity());

    // Body background
    let mut bg = Paint::default();
    bg.set_color(body_bg);
    pm.fill_rect(Rect::from_xywh(0.0, 0.0, w, h).unwrap(), &bg, Transform::identity(), Some(&mask));

    // macOS-style dark title bar (28px, matching Umbriel config!)
    let mut tb = Paint::default();
    tb.set_color(Color::from_rgba8(38, 39, 44, 255));
    pm.fill_rect(Rect::from_xywh(0.0, 0.0, w, 34.0).unwrap(), &tb, Transform::identity(), Some(&mask));

    // Traffic lights
    for (i, col) in [
        Color::from_rgba8(237, 106, 94, 255),
        Color::from_rgba8(244, 191, 79, 255),
        Color::from_rgba8(97, 197, 84, 255),
    ]
    .iter()
    .enumerate()
    {
        let mut dp = Paint::default();
        dp.anti_alias = true;
        dp.set_color(*col);
        if let Some(c) = PathBuilder::from_circle(20.0 + i as f32 * 20.0, 17.0, 6.0) {
            pm.fill_path(&c, &dp, FillRule::Winding, Transform::identity(), None);
        }
    }

    let tw = tp.measure(title, 12.5, Weight::SEMIBOLD);
    tp.draw(
        &mut pm,
        title,
        (w - tw) * 0.5,
        9.0,
        400.0,
        12.5,
        Weight::SEMIBOLD,
        false,
        TextColor::rgba(218, 222, 230, 235),
    );

    // Subtle window border
    let mut bdr = Paint::default();
    bdr.anti_alias = true;
    bdr.set_color(Color::from_rgba8(255, 255, 255, 34));
    let mut st = Stroke::default();
    st.width = 1.2;
    pm.stroke_path(&clip_path, &bdr, &st, Transform::identity(), None);
    pm
}

fn fill_rrect(pm: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, col: Color) {
    let p = rrect(x, y, w, h, r);
    let mut paint = Paint::default();
    paint.anti_alias = true;
    paint.set_color(col);
    pm.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);
}

fn build_dummy_apps(tp: &mut TextPainter) -> Vec<DummyApp> {
    // 1. Browser (B)
    let mut browser = new_window_frame(tp, "Umbriel Docs — Browser", Color::from_rgba8(20, 22, 28, 255));
    fill_rrect(&mut browser, 16.0, 46.0, WIN_W as f32 - 32.0, 34.0, 8.0, Color::from_rgba8(30, 33, 42, 255));
    tp.draw(&mut browser, "https://umbriel.dev/docs/getting-started", 32.0, 55.0, 500.0, 13.0, Weight::NORMAL, true, TextColor::rgba(147, 197, 253, 240));
    fill_rrect(&mut browser, 16.0, 96.0, 210.0, WIN_H as f32 - 114.0, 10.0, Color::from_rgba8(26, 28, 36, 255));
    for (i, item) in ["Getting Started", "Scrolling Layout", "Keybinds & Submaps", "Layer Rules", "IPC & Scripting", "Image Capture"].iter().enumerate() {
        let col = if i == 3 { TextColor::rgba(96, 165, 250, 255) } else { TextColor::rgba(175, 184, 200, 230) };
        if i == 3 {
            fill_rrect(&mut browser, 26.0, 112.0 + i as f32 * 36.0 - 5.0, 190.0, 28.0, 6.0, Color::from_rgba8(59, 130, 246, 40));
        }
        tp.draw(&mut browser, item, 36.0, 112.0 + i as f32 * 36.0, 180.0, 13.0, Weight::MEDIUM, false, col);
    }
    tp.draw(&mut browser, "Layer Rules & Backdrop Blur", 256.0, 114.0, 700.0, 28.0, Weight::BOLD, false, TextColor::rgba(244, 246, 252, 255));
    tp.draw(&mut browser, "Configure per-namespace blur, opacity thresholds, and dim overlays for", 256.0, 162.0, 780.0, 15.0, Weight::NORMAL, false, TextColor::rgba(182, 190, 208, 240));
    tp.draw(&mut browser, "Wayland layer-shell panels, launchers, and window switchers.", 256.0, 186.0, 780.0, 15.0, Weight::NORMAL, false, TextColor::rgba(182, 190, 208, 240));
    fill_rrect(&mut browser, 256.0, 230.0, 780.0, 165.0, 10.0, Color::from_rgba8(14, 16, 22, 255));
    for (i, line) in [
        "[[layer_rule]]",
        "match.namespace = \"^umbriel-switcher$\"",
        "blur = true",
        "blur_ignore_alpha = 0.5",
        "dim_behind = 0.25",
    ].iter().enumerate() {
        tp.draw(&mut browser, line, 278.0, 252.0 + i as f32 * 26.0, 720.0, 14.5, Weight::NORMAL, true, TextColor::rgba(134, 239, 172, 240));
    }
    for i in 0..3 {
        fill_rrect(&mut browser, 256.0 + i as f32 * 266.0, 424.0, 248.0, 175.0, 12.0, Color::from_rgba8(28, 31, 41, 255));
        fill_rrect(&mut browser, 274.0 + i as f32 * 266.0, 444.0, 110.0, 12.0, 6.0, Color::from_rgba8(96, 165, 250, 150));
        fill_rrect(&mut browser, 274.0 + i as f32 * 266.0, 472.0, 205.0, 10.0, 5.0, Color::from_rgba8(255, 255, 255, 40));
        fill_rrect(&mut browser, 274.0 + i as f32 * 266.0, 492.0, 180.0, 10.0, 5.0, Color::from_rgba8(255, 255, 255, 30));
        fill_rrect(&mut browser, 274.0 + i as f32 * 266.0, 512.0, 140.0, 10.0, 5.0, Color::from_rgba8(255, 255, 255, 25));
    }

    // 2. Code (C)
    let mut code = new_window_frame(tp, "switcher.rs — Code", Color::from_rgba8(22, 24, 32, 255));
    fill_rrect(&mut code, 0.0, 34.0, 220.0, WIN_H as f32 - 34.0, 0.0, Color::from_rgba8(18, 20, 27, 255));
    for (i, f) in ["Cargo.toml", "src/", "  main.rs", "  switcher.rs", "  wayland.rs", "  render.rs", "  input.rs", "  desktop.rs"].iter().enumerate() {
        let active = i == 3;
        if active {
            fill_rrect(&mut code, 8.0, 52.0 + i as f32 * 30.0 - 4.0, 204.0, 26.0, 6.0, Color::from_rgba8(59, 130, 246, 48));
        }
        tp.draw(&mut code, f, 20.0, 52.0 + i as f32 * 30.0, 190.0, 13.0, Weight::MEDIUM, true,
            if active { TextColor::rgba(147, 197, 253, 255) } else { TextColor::rgba(166, 174, 192, 225) });
    }
    let rust_lines: &[(&str, TextColor)] = &[
        ("pub fn press_char(&mut self, raw: char) -> bool {", TextColor::rgba(147, 197, 253, 255)),
        ("    let ch = raw.to_ascii_uppercase();", TextColor::rgba(226, 232, 240, 240)),
        ("    let matches = self.matching_indices(ch);", TextColor::rgba(226, 232, 240, 240)),
        ("    if matches.is_empty() {", TextColor::rgba(244, 114, 182, 245)),
        ("        self.unmatched_letter = Some(ch);", TextColor::rgba(253, 186, 116, 240)),
        ("        return false;", TextColor::rgba(244, 114, 182, 245)),
        ("    }", TextColor::rgba(226, 232, 240, 240)),
        ("", TextColor::rgba(226, 232, 240, 240)),
        ("    // Repeat keypress cycles matching windows", TextColor::rgba(118, 130, 152, 230)),
        ("    if self.active_letter == Some(ch) {", TextColor::rgba(244, 114, 182, 245)),
        ("        let next = (pos + 1) % matches.len();", TextColor::rgba(134, 239, 172, 245)),
        ("        self.selected = Some(matches[next]);", TextColor::rgba(134, 239, 172, 245)),
        ("        return true;", TextColor::rgba(244, 114, 182, 245)),
        ("    }", TextColor::rgba(226, 232, 240, 240)),
        ("    self.active_letter = Some(ch);", TextColor::rgba(226, 232, 240, 240)),
        ("    self.selected = Some(matches[0]);", TextColor::rgba(226, 232, 240, 240)),
        ("    true", TextColor::rgba(147, 197, 253, 255)),
        ("}", TextColor::rgba(147, 197, 253, 255)),
    ];
    for (i, (line, col)) in rust_lines.iter().enumerate() {
        tp.draw(&mut code, &format!("{:>2}", i + 1), 240.0, 62.0 + i as f32 * 28.0, 30.0, 13.5, Weight::NORMAL, true, TextColor::rgba(92, 102, 122, 210));
        tp.draw(&mut code, line, 282.0, 62.0 + i as f32 * 28.0, 800.0, 14.0, Weight::NORMAL, true, *col);
    }

    // 3. Files (F)
    let mut files = new_window_frame(tp, "Projects — Files", Color::from_rgba8(22, 24, 30, 255));
    fill_rrect(&mut files, 0.0, 34.0, 210.0, WIN_H as f32 - 34.0, 0.0, Color::from_rgba8(18, 20, 25, 255));
    for (i, place) in ["Home", "Projects", "Documents", "Downloads", "Screenshots"].iter().enumerate() {
        if i == 1 {
            fill_rrect(&mut files, 10.0, 52.0 + i as f32 * 34.0 - 4.0, 190.0, 28.0, 7.0, Color::from_rgba8(59, 130, 246, 52));
        }
        tp.draw(&mut files, place, 24.0, 52.0 + i as f32 * 34.0, 170.0, 13.5, Weight::MEDIUM, false, TextColor::rgba(218, 224, 236, 240));
    }
    let folders = [
        ("umbriel-switcher", Color::from_rgba8(96, 165, 250, 235)),
        ("umbriel-notif", Color::from_rgba8(168, 85, 247, 235)),
        ("dotfiles", Color::from_rgba8(52, 211, 153, 235)),
        ("design-assets", Color::from_rgba8(251, 191, 36, 235)),
        ("benchmarks", Color::from_rgba8(244, 114, 182, 235)),
        ("notes", Color::from_rgba8(56, 189, 248, 235)),
    ];
    for (idx, (fname, col)) in folders.iter().enumerate() {
        let r = idx / 3;
        let c = idx % 3;
        let fx = 250.0 + c as f32 * 270.0;
        let fy = 78.0 + r as f32 * 210.0;
        fill_rrect(&mut files, fx, fy, 235.0, 175.0, 14.0, Color::from_rgba8(30, 33, 42, 255));
        fill_rrect(&mut files, fx + 24.0, fy + 26.0, 54.0, 16.0, 5.0, *col);
        fill_rrect(&mut files, fx + 24.0, fy + 36.0, 112.0, 76.0, 10.0, *col);
        tp.draw(&mut files, fname, fx + 24.0, fy + 130.0, 195.0, 14.0, Weight::SEMIBOLD, false, TextColor::rgba(235, 240, 248, 250));
    }

    // 4. Slack (S #1)
    let mut slack = new_window_frame(tp, "#engineering — Acme Corp — Slack", Color::from_rgba8(26, 29, 33, 255));
    fill_rrect(&mut slack, 0.0, 34.0, 235.0, WIN_H as f32 - 34.0, 0.0, Color::from_rgba8(30, 24, 36, 255));
    tp.draw(&mut slack, "Acme Engineering", 20.0, 52.0, 200.0, 15.0, Weight::BOLD, false, TextColor::rgba(244, 244, 248, 255));
    for (i, ch) in ["# general", "# engineering", "# releases", "# design-review", "# random"].iter().enumerate() {
        if i == 1 {
            fill_rrect(&mut slack, 10.0, 92.0 + i as f32 * 32.0 - 4.0, 215.0, 26.0, 6.0, Color::from_rgba8(59, 130, 246, 155));
        }
        tp.draw(&mut slack, ch, 22.0, 92.0 + i as f32 * 32.0, 195.0, 13.5, Weight::MEDIUM, false, TextColor::rgba(225, 228, 238, 245));
    }
    let msgs = [
        ("Alex", "12:18 PM", "Just shipped the new hold-CMD switcher with live previews!", Color::from_rgba8(59, 130, 246, 255)),
        ("Maya", "12:20 PM", "The repeat-letter cycling for Slack & Spotify feels super crisp.", Color::from_rgba8(236, 72, 153, 255)),
        ("Deploy Bot", "12:24 PM", "Release v1.0.0 built & verified in 18s (all 6 tests passing).", Color::from_rgba8(34, 197, 94, 255)),
        ("Sam", "12:27 PM", "Tap-then-hold for instant bounce + arrow passthrough is awesome.", Color::from_rgba8(245, 158, 11, 255)),
    ];
    for (i, (who, time, body, col)) in msgs.iter().enumerate() {
        let my = 72.0 + i as f32 * 118.0;
        fill_rrect(&mut slack, 262.0, my, 42.0, 42.0, 10.0, *col);
        tp.draw(&mut slack, who, 318.0, my + 2.0, 200.0, 14.5, Weight::BOLD, false, TextColor::rgba(245, 247, 252, 255));
        tp.draw(&mut slack, time, 440.0, my + 4.0, 120.0, 12.0, Weight::NORMAL, false, TextColor::rgba(148, 155, 170, 220));
        tp.draw(&mut slack, body, 318.0, my + 28.0, 760.0, 14.5, Weight::NORMAL, false, TextColor::rgba(210, 216, 228, 245));
    }
    fill_rrect(&mut slack, 262.0, WIN_H as f32 - 66.0, WIN_W as f32 - 290.0, 44.0, 10.0, Color::from_rgba8(36, 39, 46, 255));
    tp.draw(&mut slack, "Message #engineering", 282.0, WIN_H as f32 - 53.0, 400.0, 13.5, Weight::NORMAL, false, TextColor::rgba(140, 148, 164, 210));

    // 5. Spotify (S #2)
    let mut spotify = new_window_frame(tp, "Midnight Synthwave — Spotify", Color::from_rgba8(16, 18, 20, 255));
    // Hero album banner
    let hero_path = rrect(24.0, 52.0, WIN_W as f32 - 48.0, 210.0, 14.0);
    let hero_grad = LinearGradient::new(
        Point::from_xy(24.0, 52.0),
        Point::from_xy(WIN_W as f32 - 24.0, 262.0),
        vec![
            GradientStop::new(0.0, Color::from_rgba8(22, 101, 52, 255)),
            GradientStop::new(1.0, Color::from_rgba8(15, 23, 42, 255)),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    )
    .unwrap();
    let mut hp = Paint::default();
    hp.shader = hero_grad;
    spotify.fill_path(&hero_path, &hp, FillRule::Winding, Transform::identity(), None);
    fill_rrect(&mut spotify, 48.0, 76.0, 162.0, 162.0, 12.0, Color::from_rgba8(34, 197, 94, 235));
    fill_rrect(&mut spotify, 72.0, 100.0, 114.0, 114.0, 57.0, Color::from_rgba8(16, 24, 28, 215));
    tp.draw(&mut spotify, "PLAYLIST", 236.0, 90.0, 200.0, 11.5, Weight::BOLD, false, TextColor::rgba(134, 239, 172, 245));
    tp.draw(&mut spotify, "Deep Focus Synthwave", 236.0, 114.0, 700.0, 34.0, Weight::BOLD, false, TextColor::rgba(255, 255, 255, 255));
    tp.draw(&mut spotify, "42 tracks  ·  2 hr 48 min", 236.0, 168.0, 400.0, 14.0, Weight::MEDIUM, false, TextColor::rgba(203, 213, 225, 230));
    for (i, (trk, artist, dur)) in [
        ("01   Neon Drift", "Solar Echoes", "3:42"),
        ("02   Wayland Nights", "Kinetix", "4:15"),
        ("03   Alpine Terminal", "Cold Circuit", "3:58"),
        ("04   Glass Horizon", "Luma", "4:31"),
        ("05   Zero Latency", "Pulseform", "3:29"),
    ].iter().enumerate() {
        let ty = 290.0 + i as f32 * 52.0;
        if i == 1 {
            fill_rrect(&mut spotify, 24.0, ty - 8.0, WIN_W as f32 - 48.0, 42.0, 8.0, Color::from_rgba8(34, 197, 94, 34));
        }
        tp.draw(&mut spotify, trk, 44.0, ty, 380.0, 14.5, Weight::SEMIBOLD, false,
            if i == 1 { TextColor::rgba(74, 222, 128, 255) } else { TextColor::rgba(235, 240, 248, 245) });
        tp.draw(&mut spotify, artist, 480.0, ty + 1.0, 280.0, 13.5, Weight::NORMAL, false, TextColor::rgba(156, 163, 175, 235));
        tp.draw(&mut spotify, dur, WIN_W as f32 - 90.0, ty + 1.0, 60.0, 13.5, Weight::NORMAL, true, TextColor::rgba(156, 163, 175, 235));
    }
    // Bottom playback bar
    fill_rrect(&mut spotify, 24.0, WIN_H as f32 - 64.0, WIN_W as f32 - 48.0, 46.0, 10.0, Color::from_rgba8(24, 27, 32, 255));
    fill_rrect(&mut spotify, 340.0, WIN_H as f32 - 44.0, 440.0, 6.0, 3.0, Color::from_rgba8(255, 255, 255, 35));
    fill_rrect(&mut spotify, 340.0, WIN_H as f32 - 44.0, 270.0, 6.0, 3.0, Color::from_rgba8(74, 222, 128, 255));

    // 6. Terminal (T)
    let mut term = new_window_frame(tp, "ghostty — ~/projects/umbriel-switcher", Color::from_rgba8(15, 17, 23, 255));
    let term_lines: &[(&str, TextColor)] = &[
        ("❯ cargo test --quiet", TextColor::rgba(147, 197, 253, 255)),
        ("  running 6 tests", TextColor::rgba(180, 188, 204, 230)),
        ("  test input::tests::tap_then_hold_opens_instantly ... ok", TextColor::rgba(74, 222, 128, 245)),
        ("  test input::tests::repeated_cmd_arrow_never_triggers_double_tap ... ok", TextColor::rgba(74, 222, 128, 245)),
        ("  test switcher::tests::single_and_cycling_letter_matches ... ok", TextColor::rgba(74, 222, 128, 245)),
        ("  test result: ok. 6 passed; 0 failed; finished in 0.00s", TextColor::rgba(74, 222, 128, 255)),
        ("", TextColor::rgba(255, 255, 255, 255)),
        ("❯ systemctl --user status umbriel-switcher.service", TextColor::rgba(147, 197, 253, 255)),
        ("● umbriel-switcher.service - rcmd-style hold-CMD window switcher", TextColor::rgba(243, 244, 246, 255)),
        ("     Active: active (running) · Memory: 18.4M", TextColor::rgba(74, 222, 128, 245)),
        ("     daemon running (trigger=LeftSuper, hold=200ms, double_tap=280ms)", TextColor::rgba(196, 204, 220, 235)),
        ("", TextColor::rgba(255, 255, 255, 255)),
        ("❯ _", TextColor::rgba(147, 197, 253, 255)),
    ];
    for (i, (line, col)) in term_lines.iter().enumerate() {
        tp.draw(&mut term, line, 28.0, 58.0 + i as f32 * 30.0, WIN_W as f32 - 56.0, 15.0, Weight::NORMAL, true, *col);
    }

    vec![
        DummyApp {
            id: "dummy-browser",
            app_id: "dummy-browser",
            app_name: "Browser",
            title: "Umbriel Docs — Layer Rules",
            shortcut: 'B',
            ws_idx: 1,
            ws_label: "W1",
            accent: Color::from_rgba8(59, 130, 246, 255),
            window_pixmap: browser,
        },
        DummyApp {
            id: "dummy-code",
            app_id: "dummy-code",
            app_name: "Code",
            title: "switcher.rs — umbriel-switcher",
            shortcut: 'C',
            ws_idx: 1,
            ws_label: "W1",
            accent: Color::from_rgba8(14, 165, 233, 255),
            window_pixmap: code,
        },
        DummyApp {
            id: "dummy-files",
            app_id: "dummy-files",
            app_name: "Files",
            title: "~/projects",
            shortcut: 'F',
            ws_idx: 3,
            ws_label: "W3",
            accent: Color::from_rgba8(245, 158, 11, 255),
            window_pixmap: files,
        },
        DummyApp {
            id: "dummy-slack",
            app_id: "dummy-slack",
            app_name: "Slack",
            title: "#engineering — Acme Corp",
            shortcut: 'S',
            ws_idx: 2,
            ws_label: "W2",
            accent: Color::from_rgba8(236, 72, 153, 255),
            window_pixmap: slack,
        },
        DummyApp {
            id: "dummy-spotify",
            app_id: "dummy-spotify",
            app_name: "Spotify",
            title: "Deep Focus Synthwave",
            shortcut: 'S',
            ws_idx: 2,
            ws_label: "W2",
            accent: Color::from_rgba8(34, 197, 94, 255),
            window_pixmap: spotify,
        },
        DummyApp {
            id: "dummy-terminal",
            app_id: "dummy-terminal",
            app_name: "Terminal",
            title: "ghostty — ~/projects/umbriel-switcher",
            shortcut: 'T',
            ws_idx: 1,
            ws_label: "W1",
            accent: Color::from_rgba8(139, 92, 246, 255),
            window_pixmap: term,
        },
    ]
}

fn downscale_pixmap(src: &Pixmap, max_w: u32) -> Pixmap {
    let scale = (max_w as f32 / src.width() as f32).min(1.0);
    let nw = ((src.width() as f32 * scale).round() as u32).max(1);
    let nh = ((src.height() as f32 * scale).round() as u32).max(1);
    let mut dst = Pixmap::new(nw, nh).unwrap();
    let mut pp = PixmapPaint::default();
    pp.quality = FilterQuality::Bilinear;
    dst.draw_pixmap(0, 0, src.as_ref(), &pp, Transform::from_scale(scale, scale), None);
    dst
}

fn rrect(x: f32, y: f32, w: f32, h: f32, r: f32) -> SkPath {
    let r = r.min(w * 0.5).min(h * 0.5).max(0.0);
    let mut pb = PathBuilder::new();
    let k = 0.5522848 * r;
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
        .unwrap_or_else(|| PathBuilder::from_rect(Rect::from_xywh(x, y, w.max(1.0), h.max(1.0)).unwrap()))
}
