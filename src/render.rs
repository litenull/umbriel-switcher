use cosmic_text::{
    Attrs, Buffer, Color as TextColor, Family, FontSystem, Metrics, Shaping, SwashCache, Weight,
    Wrap,
};
use std::collections::{HashMap, HashSet};
use tiny_skia::{
    Color, FillRule, FilterQuality, Mask, Paint, Path, PathBuilder, Pixmap, PixmapPaint, Rect,
    Stroke, Transform,
};

use crate::config::Config;
use crate::desktop::DesktopIndex;
use crate::switcher::SwitcherState;

/// A captured window preview thumbnail paired with a monotonic generation ID
/// so `Renderer` can cache pre-scaled, rounded-corner card thumbnails safely.
pub struct Thumbnail {
    pub pixmap: Pixmap,
    pub gen: u64,
}

impl Thumbnail {
    pub fn new(pixmap: Pixmap, gen: u64) -> Self {
        Self { pixmap, gen }
    }
}

struct CachedRoundedThumb {
    gen: u64,
    tw: u32,
    th: u32,
    rad_bits: u32,
    pixmap: Pixmap,
}

#[derive(Debug, Clone, Copy)]
pub struct LogicalRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl LogicalRect {
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }
}

#[derive(Debug, Clone)]
pub struct HudLayout {
    pub panel_w: u32,
    pub panel_h: u32,
    pub cols: usize,
    pub card_rects: Vec<LogicalRect>,
}

pub struct Renderer {
    font_system: FontSystem,
    swash_cache: SwashCache,
    hud_pixmap: Option<Pixmap>,
    rounded_thumb_cache: HashMap<String, CachedRoundedThumb>,
}

impl Renderer {
    pub fn new() -> Self {
        Self {
            font_system: FontSystem::new(),
            swash_cache: SwashCache::new(),
            hud_pixmap: None,
            rounded_thumb_cache: HashMap::new(),
        }
    }

    pub fn retain_thumbnails(&mut self, alive: &HashSet<&str>) {
        self.rounded_thumb_cache
            .retain(|id, _| alive.contains(id.as_str()));
    }

    pub fn remove_thumbnail(&mut self, id: &str) {
        self.rounded_thumb_cache.remove(id);
    }

    pub fn compute_layout(
        &self,
        count: usize,
        usable_w: u32,
        usable_h: u32,
        cfg: &Config,
    ) -> HudLayout {
        let pad_x = 24.0_f32;
        let header_h = 46.0_f32;
        let footer_h = 34.0_f32;
        let gap = 14.0_f32;

        if count == 0 {
            return HudLayout {
                panel_w: 420,
                panel_h: 150,
                cols: 1,
                card_rects: Vec::new(),
            };
        }

        let max_panel_w = ((usable_w as f32) * 0.88).max(480.0);
        let max_panel_h = ((usable_h as f32) * 0.84).max(300.0);

        let max_cols = cfg.max_columns.clamp(1, 6);
        let cols = if count <= max_cols {
            count
        } else if count <= max_cols * 2 {
            // Balance two rows nicely (e.g. 6 -> 3x2, 7 -> 4x2, 8 -> 4x2)
            count.div_ceil(2).min(max_cols)
        } else {
            max_cols
        };
        let rows = count.div_ceil(cols);

        let avail_w = max_panel_w - pad_x * 2.0 - gap * (cols.saturating_sub(1) as f32);
        let avail_h =
            max_panel_h - header_h - footer_h - 16.0 - gap * (rows.saturating_sub(1) as f32);

        let ideal_card_w = 290.0_f32;
        let card_w = (avail_w / cols as f32).clamp(180.0, ideal_card_w);
        // Thumbnail ~16:10 + 54px metadata footer
        let ideal_card_h = (card_w * 0.60) + 56.0;
        let card_h = (avail_h / rows as f32).min(ideal_card_h).max(148.0);

        let grid_w = cols as f32 * card_w + (cols.saturating_sub(1) as f32) * gap;
        let grid_h = rows as f32 * card_h + (rows.saturating_sub(1) as f32) * gap;

        let panel_w = (grid_w + pad_x * 2.0).ceil() as u32;
        let panel_h = (header_h + grid_h + footer_h + 14.0).ceil() as u32;

        let mut card_rects = Vec::with_capacity(count);
        for i in 0..count {
            let r = i / cols;
            let c = i % cols;
            // Center last row if partially filled
            let row_items = if r == rows - 1 {
                count - r * cols
            } else {
                cols
            };
            let row_w = row_items as f32 * card_w + (row_items.saturating_sub(1) as f32) * gap;
            let row_offset_x = (grid_w - row_w) * 0.5;

            let x = pad_x + row_offset_x + c as f32 * (card_w + gap);
            let y = header_h + r as f32 * (card_h + gap);
            card_rects.push(LogicalRect {
                x,
                y,
                w: card_w,
                h: card_h,
            });
        }

        HudLayout {
            panel_w,
            panel_h,
            cols,
            card_rects,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        state: &SwitcherState,
        layout: &HudLayout,
        thumbnails: &HashMap<String, Thumbnail>,
        desktop: &mut DesktopIndex,
        hovered: Option<usize>,
        scale: i32,
        cfg: &Config,
    ) -> Pixmap {
        self.render_reused(state, layout, thumbnails, desktop, hovered, scale, cfg)
            .clone()
    }

    /// Render into an internal reusable `Pixmap` to avoid allocating and zero-faulting
    /// a ~10-12 MB buffer on every frame.
    #[allow(clippy::too_many_arguments)]
    pub fn render_reused(
        &mut self,
        state: &SwitcherState,
        layout: &HudLayout,
        thumbnails: &HashMap<String, Thumbnail>,
        desktop: &mut DesktopIndex,
        hovered: Option<usize>,
        scale: i32,
        cfg: &Config,
    ) -> &Pixmap {
        let s = scale.max(1) as f32;
        let pw = ((layout.panel_w as f32 * s).round() as u32).max(1);
        let ph = ((layout.panel_h as f32 * s).round() as u32).max(1);

        let mut pixmap = match self.hud_pixmap.take() {
            Some(mut pm) if pm.width() == pw && pm.height() == ph => {
                pm.data_mut().fill(0);
                pm
            }
            _ => Pixmap::new(pw, ph).expect("allocate HUD pixmap"),
        };

        let w = layout.panel_w as f32;
        let h = layout.panel_h as f32;

        // 1. Frosted dark macOS/Noctalia-inspired container
        let panel_path = rounded_rect_path(0.5 * s, 0.5 * s, (w - 1.0) * s, (h - 1.0) * s, 20.0 * s);
        let mut bg_paint = Paint::default();
        bg_paint.set_color(Color::from_rgba8(22, 22, 27, 236));
        bg_paint.anti_alias = true;
        pixmap.fill_path(&panel_path, &bg_paint, FillRule::Winding, Transform::identity(), None);

        // Subtle top highlight / outer rim
        let mut border_paint = Paint::default();
        border_paint.set_color(Color::from_rgba8(255, 255, 255, 34));
        border_paint.anti_alias = true;
        let mut stroke = Stroke::default();
        stroke.width = 1.0 * s;
        pixmap.stroke_path(&panel_path, &border_paint, &stroke, Transform::identity(), None);

        // 2. Header bar
        self.draw_header(&mut pixmap, state, w, s, cfg);

        // 3. Empty state
        if state.items.is_empty() {
            self.draw_text(
                &mut pixmap,
                "No open windows",
                24.0 * s,
                64.0 * s,
                (w - 48.0) * s,
                15.0 * s,
                Weight::MEDIUM,
                TextColor::rgba(160, 165, 178, 255),
                false,
            );
            self.hud_pixmap = Some(pixmap);
            return self.hud_pixmap.as_ref().unwrap();
        }

        // 4. Window cards
        for (idx, item) in state.items.iter().enumerate() {
            let rect = layout.card_rects[idx];
            let is_selected = state.selected == Some(idx);
            let is_hovered = hovered == Some(idx);
            let matches_active_letter = state
                .active_letter
                .map(|ch| item.shortcut == ch)
                .unwrap_or(true);
            let dimmed = state.active_letter.is_some() && !matches_active_letter && !is_selected;

            self.draw_card(
                &mut pixmap,
                item,
                rect,
                thumbnails.get(&item.id),
                desktop,
                is_selected,
                is_hovered,
                matches_active_letter && state.active_letter.is_some(),
                dimmed,
                state.letter_group_position(idx),
                s,
                cfg,
            );
        }

        // 5. Footer hint bar
        self.draw_footer(&mut pixmap, state, w, h, s, cfg);

        self.hud_pixmap = Some(pixmap);
        self.hud_pixmap.as_ref().unwrap()
    }

    fn draw_header(
        &mut self,
        pixmap: &mut Pixmap,
        state: &SwitcherState,
        w: f32,
        s: f32,
        _cfg: &Config,
    ) {
        self.draw_text(
            pixmap,
            "Window Switcher",
            24.0 * s,
            13.0 * s,
            260.0 * s,
            13.5 * s,
            Weight::SEMIBOLD,
            TextColor::rgba(232, 234, 240, 245),
            false,
        );

        // Right-side status pill
        let (pill_text, pill_bg, pill_fg) = if let Some(ch) = state.active_letter {
            let matches = state.matching_indices(ch);
            let pos = state
                .selected
                .and_then(|sel| matches.iter().position(|&i| i == sel))
                .map(|p| p + 1)
                .unwrap_or(1);
            let txt = if matches.len() > 1 {
                format!("Key  {ch}  ·  {pos} / {}", matches.len())
            } else {
                format!("Key  {ch}")
            };
            (
                txt,
                Color::from_rgba8(78, 152, 255, 52),
                TextColor::rgba(147, 197, 253, 255),
            )
        } else if let Some(ch) = state.unmatched_letter {
            (
                format!("No '{ch}' window"),
                Color::from_rgba8(239, 68, 68, 48),
                TextColor::rgba(252, 165, 165, 255),
            )
        } else {
            let n = state.items.len();
            (
                format!("{n} {}", if n == 1 { "window" } else { "windows" }),
                Color::from_rgba8(255, 255, 255, 16),
                TextColor::rgba(166, 173, 189, 255),
            )
        };

        let font_sz = 11.5 * s;
        let (pill_buf, text_w_px) = self.shape_line(&pill_text, font_sz, Weight::MEDIUM, pill_fg);
        let pill_w = (text_w_px / s + 22.0).max(56.0);
        let pill_h = 22.0;
        let pill_x = w - 24.0 - pill_w;
        let pill_y = 12.0;

        let pill_path = rounded_rect_path(pill_x * s, pill_y * s, pill_w * s, pill_h * s, 11.0 * s);
        let mut p = Paint::default();
        p.set_color(pill_bg);
        p.anti_alias = true;
        pixmap.fill_path(&pill_path, &p, FillRule::Winding, Transform::identity(), None);

        self.blit_text_buffer(
            pixmap,
            &pill_buf,
            pill_x * s + (pill_w * s - text_w_px) * 0.5,
            (pill_y + 3.5) * s,
            pill_w * s,
        );
    }

    fn get_or_build_rounded_thumb(
        &mut self,
        win_id: &str,
        thumb: &Thumbnail,
        tw_u: u32,
        th_u: u32,
        thumb_rad: f32,
    ) -> Option<&Pixmap> {
        let rad_bits = thumb_rad.to_bits();
        let needs_build = match self.rounded_thumb_cache.get(win_id) {
            Some(c) => {
                c.gen != thumb.gen || c.tw != tw_u || c.th != th_u || c.rad_bits != rad_bits
            }
            None => true,
        };

        if needs_build {
            let mut card_pm = Pixmap::new(tw_u, th_u)?;
            let local_path = rounded_rect_path(0.0, 0.0, tw_u as f32, th_u as f32, thumb_rad);

            // Dark matte inside rounded corners
            let mut matte = Paint::default();
            matte.set_color(Color::from_rgba8(15, 16, 20, 255));
            matte.anti_alias = true;
            card_pm.fill_path(
                &local_path,
                &matte,
                FillRule::Winding,
                Transform::identity(),
                None,
            );

            // Tiny card-sized mask (only ~185 KB instead of 2.8 MB full-HUD mask), built ONCE per capture!
            if let Some(mut mask) = Mask::new(tw_u, th_u) {
                mask.fill_path(&local_path, FillRule::Winding, true, Transform::identity());
                let sx = tw_u as f32 / thumb.pixmap.width().max(1) as f32;
                let sy = th_u as f32 / thumb.pixmap.height().max(1) as f32;
                let fit = sx.min(sy);
                let draw_w = thumb.pixmap.width() as f32 * fit;
                let draw_h = thumb.pixmap.height() as f32 * fit;
                let dx = (tw_u as f32 - draw_w) * 0.5;
                let dy = (th_u as f32 - draw_h) * 0.5;

                let mut pp = PixmapPaint::default();
                pp.quality = FilterQuality::Bilinear;
                card_pm.draw_pixmap(
                    0,
                    0,
                    thumb.pixmap.as_ref(),
                    &pp,
                    Transform::from_scale(fit, fit).post_translate(dx, dy),
                    Some(&mask),
                );
            }

            self.rounded_thumb_cache.insert(
                win_id.to_string(),
                CachedRoundedThumb {
                    gen: thumb.gen,
                    tw: tw_u,
                    th: th_u,
                    rad_bits,
                    pixmap: card_pm,
                },
            );
        }

        self.rounded_thumb_cache.get(win_id).map(|c| &c.pixmap)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_card(
        &mut self,
        pixmap: &mut Pixmap,
        item: &crate::switcher::WindowItem,
        rect: LogicalRect,
        thumb: Option<&Thumbnail>,
        desktop: &mut DesktopIndex,
        is_selected: bool,
        is_hovered: bool,
        letter_highlighted: bool,
        dimmed: bool,
        group_pos: Option<(usize, usize)>,
        s: f32,
        cfg: &Config,
    ) {
        let cx = rect.x * s;
        let cy = rect.y * s;
        let cw = rect.w * s;
        let ch = rect.h * s;
        let rad = 12.0 * s;

        let card_path = rounded_rect_path(cx, cy, cw, ch, rad);

        // Card fill
        let mut fill = Paint::default();
        fill.anti_alias = true;
        fill.set_color(if is_selected {
            Color::from_rgba8(48, 66, 98, 225)
        } else if is_hovered {
            Color::from_rgba8(44, 46, 56, 220)
        } else {
            Color::from_rgba8(32, 33, 40, 210)
        });
        pixmap.fill_path(&card_path, &fill, FillRule::Winding, Transform::identity(), None);

        // Thumbnail region (inside card with 6px padding, pixel-aligned for 1:1 cached blit)
        let inset = 6.0 * s;
        let footer_h = 50.0 * s;
        let tx = (cx + inset).round();
        let ty = (cy + inset).round();
        let tw = (cw - inset * 2.0).max(16.0).round();
        let th = (ch - footer_h - inset).max(32.0).round();
        let thumb_rad = 8.0 * s;
        let thumb_path = rounded_rect_path(tx, ty, tw, th, thumb_rad);

        // Draw cached pre-rounded thumbnail directly (zero mask, zero scaling on repeat frames!)
        if let Some(t) = thumb {
            if let Some(cached_pm) =
                self.get_or_build_rounded_thumb(&item.id, t, tw as u32, th as u32, thumb_rad)
            {
                let pp = PixmapPaint::default();
                pixmap.draw_pixmap(
                    tx as i32,
                    ty as i32,
                    cached_pm.as_ref(),
                    &pp,
                    Transform::identity(),
                    None,
                );
            }
        } else {
            // Thumbnail background matte + large centered app icon fallback
            let mut matte = Paint::default();
            matte.set_color(Color::from_rgba8(15, 16, 20, 255));
            matte.anti_alias = true;
            pixmap.fill_path(&thumb_path, &matte, FillRule::Winding, Transform::identity(), None);

            let big_icon_sz = (44.0 * s).round() as u32;
            if let Some(icon_pm) = desktop.resolve_icon(&item.app_id, big_icon_sz) {
                let ix = (tx + (tw - big_icon_sz as f32) * 0.5).round() as i32;
                let iy = (ty + (th - big_icon_sz as f32) * 0.5).round() as i32;
                let pp = PixmapPaint::default();
                pixmap.draw_pixmap(ix, iy, icon_pm.as_ref(), &pp, Transform::identity(), None);
            }
        }

        // Subtle inner border around thumbnail
        let mut tborder = Paint::default();
        tborder.set_color(Color::from_rgba8(255, 255, 255, 20));
        tborder.anti_alias = true;
        let mut tstroke = Stroke::default();
        tstroke.width = 1.0 * s;
        pixmap.stroke_path(&thumb_path, &tborder, &tstroke, Transform::identity(), None);

        // Top-left rcmd Keycap Badge!
        let badge_h = 26.0 * s;
        let badge_text = if let Some((pos, total)) = group_pos {
            if letter_highlighted || is_selected {
                format!("{} · {pos}/{total}", item.shortcut)
            } else {
                format!("{}", item.shortcut)
            }
        } else {
            format!("{}", item.shortcut)
        };
        let badge_font = 13.0 * s;
        let key_fg = if is_selected || letter_highlighted {
            TextColor::rgba(11, 15, 24, 255)
        } else {
            TextColor::rgba(244, 246, 250, 255)
        };
        let (badge_buf, badge_text_w) =
            self.shape_line(&badge_text, badge_font, Weight::BOLD, key_fg);
        let badge_w = (badge_text_w + 16.0 * s).max(26.0 * s);
        let bx = tx + 7.0 * s;
        let by = ty + 7.0 * s;
        let badge_path = rounded_rect_path(bx, by, badge_w, badge_h, 7.0 * s);

        let mut badge_bg = Paint::default();
        badge_bg.anti_alias = true;
        badge_bg.set_color(if is_selected {
            Color::from_rgba8(76, 154, 255, 250)
        } else if letter_highlighted {
            Color::from_rgba8(59, 130, 246, 220)
        } else {
            Color::from_rgba8(18, 19, 24, 224)
        });
        pixmap.fill_path(&badge_path, &badge_bg, FillRule::Winding, Transform::identity(), None);

        let mut badge_rim = Paint::default();
        badge_rim.anti_alias = true;
        badge_rim.set_color(if is_selected {
            Color::from_rgba8(191, 219, 254, 230)
        } else {
            Color::from_rgba8(255, 255, 255, 65)
        });
        let mut bstroke = Stroke::default();
        bstroke.width = 1.0 * s;
        pixmap.stroke_path(&badge_path, &badge_rim, &bstroke, Transform::identity(), None);

        self.blit_text_buffer(
            pixmap,
            &badge_buf,
            bx + (badge_w - badge_text_w) * 0.5,
            by + 4.5 * s,
            badge_w,
        );

        // Top-right workspace pill + active dot
        if cfg.show_workspace_badge && !item.workspace_label.is_empty() {
            let ws_font = 10.5 * s;
            let (ws_buf, ws_text_w) = self.shape_line(
                &item.workspace_label,
                ws_font,
                Weight::SEMIBOLD,
                TextColor::rgba(203, 213, 225, 240),
            );
            let dot_space = if item.active { 12.0 * s } else { 0.0 };
            let ws_w = (ws_text_w + 14.0 * s + dot_space).max(26.0 * s);
            let ws_h = 20.0 * s;
            let wx = tx + tw - ws_w - 7.0 * s;
            let wy = ty + 7.0 * s;
            let ws_path = rounded_rect_path(wx, wy, ws_w, ws_h, 6.0 * s);

            let mut ws_bg = Paint::default();
            ws_bg.anti_alias = true;
            ws_bg.set_color(Color::from_rgba8(18, 19, 24, 215));
            pixmap.fill_path(&ws_path, &ws_bg, FillRule::Winding, Transform::identity(), None);

            if item.active {
                let mut dot = Paint::default();
                dot.anti_alias = true;
                dot.set_color(Color::from_rgba8(74, 222, 128, 255));
                if let Some(circle) = PathBuilder::from_circle(wx + 9.0 * s, wy + ws_h * 0.5, 3.2 * s)
                {
                    pixmap.fill_path(&circle, &dot, FillRule::Winding, Transform::identity(), None);
                }
            }

            let text_x_ws = if item.active {
                wx + 7.0 * s + dot_space
            } else {
                wx + (ws_w - ws_text_w) * 0.5
            };
            self.blit_text_buffer(pixmap, &ws_buf, text_x_ws, wy + 3.0 * s, ws_w);
        }

        // Bottom metadata row: App Icon + App Name (with highlighted first char!) + Window Title
        let meta_y = ty + th + 6.0 * s;
        let icon_px = (26.0 * s).round() as u32;
        let icon_x = cx + 10.0 * s;
        let icon_y = meta_y + 6.0 * s;

        if let Some(icon_pm) = desktop.resolve_icon(&item.app_id, icon_px) {
            let pp = PixmapPaint::default();
            pixmap.draw_pixmap(
                icon_x.round() as i32,
                icon_y.round() as i32,
                icon_pm.as_ref(),
                &pp,
                Transform::identity(),
                None,
            );
        } else {
            // Stylized rounded fallback badge with app's initial
            let fb_path = rounded_rect_path(icon_x, icon_y, icon_px as f32, icon_px as f32, 7.0 * s);
            let mut fb = Paint::default();
            fb.anti_alias = true;
            fb.set_color(Color::from_rgba8(62, 72, 94, 255));
            pixmap.fill_path(&fb_path, &fb, FillRule::Winding, Transform::identity(), None);
            let init = item.shortcut.to_string();
            self.draw_text(
                pixmap,
                &init,
                icon_x + 8.0 * s,
                icon_y + 4.5 * s,
                icon_px as f32,
                13.0 * s,
                Weight::BOLD,
                TextColor::rgba(240, 244, 255, 255),
                false,
            );
        }

        let text_x = icon_x + icon_px as f32 + 9.0 * s;
        let text_max_w = (cx + cw - text_x - 10.0 * s).max(40.0);

        // App name with first matching character accented
        self.draw_app_name_highlighted(
            pixmap,
            &item.app_name,
            text_x,
            meta_y + 1.0 * s,
            text_max_w,
            12.5 * s,
            is_selected || letter_highlighted,
        );

        // Secondary window title (if identical to app_name, show clean workspace label)
        let fallback_ws;
        let subtitle = if item.title.is_empty() || item.title.eq_ignore_ascii_case(&item.app_name) {
            if item.workspace_index < 999 {
                fallback_ws = format!("Workspace {}", item.workspace_index);
                fallback_ws.as_str()
            } else {
                item.app_id.as_str()
            }
        } else {
            item.title.as_str()
        };
        self.draw_text(
            pixmap,
            subtitle,
            text_x,
            meta_y + 19.5 * s,
            text_max_w,
            10.8 * s,
            Weight::NORMAL,
            TextColor::rgba(156, 163, 175, 240),
            true,
        );

        // Dim non-matching cards smoothly when filtering by letter
        if dimmed {
            let mut veil = Paint::default();
            veil.anti_alias = true;
            veil.set_color(Color::from_rgba8(16, 16, 20, 145));
            pixmap.fill_path(&card_path, &veil, FillRule::Winding, Transform::identity(), None);
        }

        // Card border / luminous focus ring
        let mut cborder = Paint::default();
        cborder.anti_alias = true;
        let mut cstroke = Stroke::default();
        if is_selected {
            cborder.set_color(Color::from_rgba8(96, 165, 250, 255));
            cstroke.width = 2.5 * s;
        } else if letter_highlighted {
            cborder.set_color(Color::from_rgba8(96, 165, 250, 150));
            cstroke.width = 1.5 * s;
        } else if is_hovered {
            cborder.set_color(Color::from_rgba8(255, 255, 255, 75));
            cstroke.width = 1.2 * s;
        } else {
            cborder.set_color(Color::from_rgba8(255, 255, 255, 22));
            cstroke.width = 1.0 * s;
        }
        pixmap.stroke_path(&card_path, &cborder, &cstroke, Transform::identity(), None);
    }

    fn draw_footer(
        &mut self,
        pixmap: &mut Pixmap,
        state: &SwitcherState,
        w: f32,
        h: f32,
        s: f32,
        cfg: &Config,
    ) {
        let key_lbl = cfg.trigger_key.release_label();
        let hint = if state.selected.is_some() {
            format!(
                "Release {key_lbl} to switch  ·  Press same letter to cycle  ·  Enter to confirm  ·  Esc to cancel"
            )
        } else {
            format!(
                "Type first letter to jump  ·  Press again to cycle  ·  Click or Arrows to select  ·  Release {key_lbl} to close"
            )
        };
        self.draw_text(
            pixmap,
            &hint,
            24.0 * s,
            (h - 24.0) * s,
            (w - 48.0) * s,
            10.8 * s,
            Weight::NORMAL,
            TextColor::rgba(148, 155, 170, 225),
            true,
        );
    }

    fn draw_app_name_highlighted(
        &mut self,
        pixmap: &mut Pixmap,
        name: &str,
        x: f32,
        y: f32,
        max_w: f32,
        font_size: f32,
        emphasize: bool,
    ) {
        let mut buf = Buffer::new(
            &mut self.font_system,
            Metrics::new(font_size, font_size * 1.3),
        );
        buf.set_wrap(&mut self.font_system, Wrap::None);
        buf.set_size(&mut self.font_system, Some(max_w), Some(font_size * 1.5));

        let base_attrs = Attrs::new()
            .family(Family::Name("Inter"))
            .weight(Weight::SEMIBOLD)
            .color(TextColor::rgba(243, 244, 246, 255));
        let accent_attrs = Attrs::new()
            .family(Family::Name("Inter"))
            .weight(Weight::BOLD)
            .color(if emphasize {
                TextColor::rgba(125, 189, 255, 255)
            } else {
                TextColor::rgba(96, 165, 250, 255)
            });

        // Split at the first alphanumeric character so it gets highlighted
        if let Some((byte_idx, ch)) = name
            .char_indices()
            .find(|(_, c)| c.is_ascii_alphanumeric())
        {
            let end = byte_idx + ch.len_utf8();
            let mut spans: Vec<(&str, Attrs)> = Vec::new();
            if byte_idx > 0 {
                spans.push((&name[..byte_idx], base_attrs));
            }
            spans.push((&name[byte_idx..end], accent_attrs));
            if end < name.len() {
                spans.push((&name[end..], base_attrs));
            }
            buf.set_rich_text(&mut self.font_system, spans, base_attrs, Shaping::Advanced);
        } else {
            buf.set_text(&mut self.font_system, name, base_attrs, Shaping::Advanced);
        }
        buf.shape_until_scroll(&mut self.font_system, false);
        self.blit_text_buffer(pixmap, &buf, x, y, max_w);
    }

    /// Shape a single-line string once and return both the shaped buffer and its pixel width.
    fn shape_line(
        &mut self,
        text: &str,
        font_size: f32,
        weight: Weight,
        color: TextColor,
    ) -> (Buffer, f32) {
        let mut buf = Buffer::new(
            &mut self.font_system,
            Metrics::new(font_size, font_size * 1.3),
        );
        buf.set_wrap(&mut self.font_system, Wrap::None);
        let attrs = Attrs::new()
            .family(Family::Name("Inter"))
            .weight(weight)
            .color(color);
        buf.set_text(&mut self.font_system, text, attrs, Shaping::Advanced);
        buf.shape_until_scroll(&mut self.font_system, false);
        let w = buf
            .layout_runs()
            .map(|run| run.line_w)
            .fold(0.0_f32, f32::max);
        (buf, w)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text(
        &mut self,
        pixmap: &mut Pixmap,
        text: &str,
        x: f32,
        y: f32,
        max_w: f32,
        font_size: f32,
        weight: Weight,
        color: TextColor,
        truncate: bool,
    ) {
        let display = if truncate {
            truncate_to_width(text, max_w, font_size)
        } else {
            text.to_string()
        };
        let mut buf = Buffer::new(
            &mut self.font_system,
            Metrics::new(font_size, font_size * 1.3),
        );
        buf.set_wrap(&mut self.font_system, Wrap::None);
        buf.set_size(&mut self.font_system, Some(max_w), Some(font_size * 1.5));

        let attrs = Attrs::new()
            .family(Family::Name("Inter"))
            .weight(weight)
            .color(color);
        buf.set_text(&mut self.font_system, &display, attrs, Shaping::Advanced);
        buf.shape_until_scroll(&mut self.font_system, false);
        self.blit_text_buffer(pixmap, &buf, x, y, max_w);
    }

    fn blit_text_buffer(
        &mut self,
        pixmap: &mut Pixmap,
        buf: &Buffer,
        origin_x: f32,
        origin_y: f32,
        clip_w: f32,
    ) {
        let pm_w = pixmap.width() as i32;
        let pm_h = pixmap.height() as i32;
        let max_x = (origin_x + clip_w).ceil() as i32;
        let data = pixmap.data_mut();

        buf.draw(
            &mut self.font_system,
            &mut self.swash_cache,
            TextColor::rgba(255, 255, 255, 255),
            |gx, gy, _w, _h, color| {
                let px = origin_x.round() as i32 + gx;
                let py = origin_y.round() as i32 + gy;
                if px < 0 || py < 0 || px >= pm_w || py >= pm_h || px >= max_x {
                    return;
                }
                let a = color.a() as u32;
                if a == 0 {
                    return;
                }
                let idx = ((py * pm_w + px) * 4) as usize;
                let sr = (color.r() as u32 * a + 127) / 255;
                let sg = (color.g() as u32 * a + 127) / 255;
                let sb = (color.b() as u32 * a + 127) / 255;
                let inv_a = 255 - a;

                let dr = data[idx] as u32;
                let dg = data[idx + 1] as u32;
                let db = data[idx + 2] as u32;
                let da = data[idx + 3] as u32;

                data[idx] = (sr + (dr * inv_a + 127) / 255).min(255) as u8;
                data[idx + 1] = (sg + (dg * inv_a + 127) / 255).min(255) as u8;
                data[idx + 2] = (sb + (db * inv_a + 127) / 255).min(255) as u8;
                data[idx + 3] = (a + (da * inv_a + 127) / 255).min(255) as u8;
            },
        );
    }
}

fn truncate_to_width(text: &str, max_w: f32, font_size: f32) -> String {
    // Fast conservative estimate for Inter (~0.52em avg char width)
    let max_chars = ((max_w / (font_size * 0.54)).floor() as usize).max(4);
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Path {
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

/// Fast 2x2 box downscale of a Wayland XRGB8888/ARGB8888 (little-endian BGRX) buffer
/// into a premultiplied RGBA `tiny_skia::Pixmap` capped at `max_dim` on its longest edge.
pub fn downscale_bgrx_to_pixmap(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    stride: u32,
    max_dim: u32,
) -> Option<Pixmap> {
    if src_w == 0 || src_h == 0 || (stride as usize) * (src_h as usize) > src.len() {
        return None;
    }

    let longest = src_w.max(src_h);
    let (dst_w, dst_h) = if longest > max_dim {
        let scale = max_dim as f32 / longest as f32;
        (
            ((src_w as f32 * scale).round() as u32).max(1),
            ((src_h as f32 * scale).round() as u32).max(1),
        )
    } else {
        (src_w, src_h)
    };

    let mut pm = Pixmap::new(dst_w, dst_h)?;
    let dst = pm.data_mut();
    let stride = stride as usize;
    let max_sx = src_w as usize - 1;
    let max_sy = src_h as usize - 1;

    // Precompute X byte-offset lookup tables once so the inner loop has zero float math
    let scale_x = src_w as f32 / dst_w as f32;
    let scale_y = src_h as f32 / dst_h as f32;
    let sx0_lut: Vec<usize> = (0..dst_w)
        .map(|dx| ((((dx as f32 + 0.25) * scale_x) as usize).min(max_sx)) * 4)
        .collect();
    let sx1_lut: Vec<usize> = (0..dst_w)
        .map(|dx| ((((dx as f32 + 0.75) * scale_x) as usize).min(max_sx)) * 4)
        .collect();

    for dy in 0..dst_h {
        let sy0 = (((dy as f32 + 0.25) * scale_y) as usize).min(max_sy);
        let sy1 = (((dy as f32 + 0.75) * scale_y) as usize).min(max_sy);
        let row0 = &src[sy0 * stride..(sy0 + 1) * stride];
        let row1 = &src[sy1 * stride..(sy1 + 1) * stride];
        let dst_row = &mut dst[(dy * dst_w) as usize * 4..((dy + 1) * dst_w) as usize * 4];

        for dx in 0..dst_w as usize {
            let x0 = sx0_lut[dx];
            let x1 = sx1_lut[dx];

            let b = (row0[x0] as u32 + row0[x1] as u32 + row1[x0] as u32 + row1[x1] as u32 + 2) >> 2;
            let g = (row0[x0 + 1] as u32
                + row0[x1 + 1] as u32
                + row1[x0 + 1] as u32
                + row1[x1 + 1] as u32
                + 2)
                >> 2;
            let r = (row0[x0 + 2] as u32
                + row0[x1 + 2] as u32
                + row1[x0 + 2] as u32
                + row1[x1 + 2] as u32
                + 2)
                >> 2;

            let out = dx * 4;
            dst_row[out] = r as u8;
            dst_row[out + 1] = g as u8;
            dst_row[out + 2] = b as u8;
            dst_row[out + 3] = 255;
        }
    }

    Some(pm)
}

/// Convert premultiplied RGBA `tiny_skia::Pixmap` to little-endian ARGB8888 (BGRA bytes) for `wl_shm`.
pub fn copy_pixmap_to_wl_argb8888(pixmap: &Pixmap, dst: &mut [u8]) {
    let src = pixmap.data();
    let len = src.len().min(dst.len());
    for (s, d) in src[..len].chunks_exact(4).zip(dst[..len].chunks_exact_mut(4)) {
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
        d[3] = s[3];
    }
}
