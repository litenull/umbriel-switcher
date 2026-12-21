use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm,
    wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1, ext_foreign_toplevel_list_v1,
};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_foreign_toplevel_image_capture_source_manager_v1, ext_image_capture_source_v1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1, ext_image_copy_capture_manager_v1,
    ext_image_copy_capture_session_v1,
};
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
    zwp_keyboard_shortcuts_inhibit_manager_v1, zwp_keyboard_shortcuts_inhibitor_v1,
};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use crate::config::Config;
use crate::desktop::DesktopIndex;
use crate::input::{InputMonitor, TriggerEvent};
use crate::render::{
    copy_pixmap_to_wl_argb8888, downscale_bgrx_to_pixmap, HudLayout, Renderer, Thumbnail,
};
use crate::switcher::SwitcherState;
use crate::umbriel::{self, MruTracker};

// Linux evdev keycodes delivered by wl_keyboard::Event::Key
const KEY_ESC: u32 = 1;
const KEY_BACKSPACE: u32 = 14;
const KEY_TAB: u32 = 15;
const KEY_ENTER: u32 = 28;
const KEY_KPENTER: u32 = 96;
const KEY_UP: u32 = 103;
const KEY_LEFT: u32 = 105;
const KEY_RIGHT: u32 = 106;
const KEY_DOWN: u32 = 108;
const BTN_LEFT: u32 = 0x110;

/// Cap simultaneous GPU->CPU window captures so the compositor stays silky smooth
/// and responsive to keypresses while thumbnails stream in.
const MAX_CONCURRENT_CAPTURES: usize = 2;

/// Non-active windows captured more recently than this are reused immediately without re-capturing.
const THUMB_FRESH_TTL: Duration = Duration::from_secs(2);

struct ShmMem {
    fd: OwnedFd,
    ptr: *mut u8,
    size: usize,
}

impl ShmMem {
    fn new(name: &str, size: usize) -> Option<Self> {
        let cname = std::ffi::CString::new(name).ok()?;
        let raw_fd = unsafe { libc::memfd_create(cname.as_ptr(), libc::MFD_CLOEXEC) };
        if raw_fd < 0 {
            return None;
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        if unsafe { libc::ftruncate(fd.as_raw_fd(), size as libc::off_t) } != 0 {
            return None;
        }
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return None;
        }
        Some(Self {
            fd,
            ptr: ptr as *mut u8,
            size,
        })
    }

    fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.size) }
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.size) }
    }
}

impl Drop for ShmMem {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr as *mut libc::c_void, self.size);
        }
    }
}

struct ShmSlot {
    mem: ShmMem,
    pool: wl_shm_pool::WlShmPool,
    buffer: wl_buffer::WlBuffer,
    width: i32,
    height: i32,
    busy: bool,
}

impl ShmSlot {
    fn destroy_wayland_objs(&self) {
        self.buffer.destroy();
        self.pool.destroy();
    }
}

struct OutputInfo {
    proxy: wl_output::WlOutput,
    name: String,
    scale: i32,
    logical_w: u32,
    logical_h: u32,
}

struct ForeignToplevel {
    handle: ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1,
    identifier: String,
    app_id: String,
    title: String,
}

struct CaptureJob {
    window_id: String,
    source: ext_image_capture_source_v1::ExtImageCaptureSourceV1,
    session: ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
    frame: Option<ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1>,
    pool: Option<wl_shm_pool::WlShmPool>,
    buffer: Option<wl_buffer::WlBuffer>,
    mem: Option<ShmMem>,
    width: u32,
    height: u32,
    shm_formats: Vec<wl_shm::Format>,
}

impl CaptureJob {
    fn cleanup(&mut self) -> Option<ShmMem> {
        if let Some(f) = self.frame.take() {
            f.destroy();
        }
        if let Some(b) = self.buffer.take() {
            b.destroy();
        }
        if let Some(p) = self.pool.take() {
            p.destroy();
        }
        let mem = self.mem.take();
        self.session.destroy();
        self.source.destroy();
        mem
    }
}

struct OverlaySurface {
    surface: wl_surface::WlSurface,
    layer_surface: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    inhibitor: Option<zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1>,
    configured: bool,
    first_frame_done: bool,
    scale: i32,
    layout: HudLayout,
    dirty: bool,
}

impl OverlaySurface {
    fn destroy(mut self) {
        if let Some(inh) = self.inhibitor.take() {
            inh.destroy();
        }
        self.layer_surface.destroy();
        self.surface.destroy();
    }
}

pub struct AppState {
    conn: Connection,
    cfg: Config,
    desktop: DesktopIndex,
    renderer: Renderer,
    mru: MruTracker,

    // Wayland globals
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    seat: Option<wl_seat::WlSeat>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    shortcuts_inhibit_mgr:
        Option<zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1>,
    toplevel_list: Option<ext_foreign_toplevel_list_v1::ExtForeignToplevelListV1>,
    capture_src_mgr: Option<
        ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1,
    >,
    capture_mgr: Option<ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1>,

    outputs: Vec<OutputInfo>,
    toplevels: HashMap<wayland_client::backend::ObjectId, ForeignToplevel>,

    // Reusable double-buffered SHM slots for the HUD surface (persisted across opens!)
    hud_shm_slots: Vec<ShmSlot>,

    // Staggered live capture state + reusable capture SHM pool
    pending_captures: VecDeque<String>,
    capture_jobs: HashMap<wayland_client::backend::ObjectId, CaptureJob>,
    frame_to_session: HashMap<wayland_client::backend::ObjectId, wayland_client::backend::ObjectId>,
    capture_shm_pool: Vec<ShmMem>,
    thumbnails: HashMap<String, Thumbnail>,
    thumb_times: HashMap<String, Instant>,
    next_thumb_gen: u64,

    // Keymap: evdev keycode -> lowercase ASCII char
    keymap: HashMap<u32, char>,
    shift_pressed: bool,

    // Pointer state
    pointer_x: f32,
    pointer_y: f32,
    hovered_card: Option<usize>,

    // Active overlay state
    overlay: Option<OverlaySurface>,
    switcher: Option<SwitcherState>,
    submap_entered: bool,

    // One-shot / exit control
    once_mode: bool,
    should_exit: bool,
}

impl AppState {
    fn new(conn: Connection, cfg: Config, once_mode: bool) -> Self {
        Self {
            conn,
            cfg,
            desktop: DesktopIndex::load(),
            renderer: Renderer::new(),
            mru: MruTracker::spawn(),
            compositor: None,
            shm: None,
            layer_shell: None,
            seat: None,
            keyboard: None,
            pointer: None,
            shortcuts_inhibit_mgr: None,
            toplevel_list: None,
            capture_src_mgr: None,
            capture_mgr: None,
            outputs: Vec::new(),
            toplevels: HashMap::new(),
            hud_shm_slots: Vec::with_capacity(2),
            pending_captures: VecDeque::new(),
            capture_jobs: HashMap::new(),
            frame_to_session: HashMap::new(),
            capture_shm_pool: Vec::with_capacity(MAX_CONCURRENT_CAPTURES),
            thumbnails: HashMap::new(),
            thumb_times: HashMap::new(),
            next_thumb_gen: 1,
            keymap: default_qwerty_map(),
            shift_pressed: false,
            pointer_x: -1.0,
            pointer_y: -1.0,
            hovered_card: None,
            overlay: None,
            switcher: None,
            submap_entered: false,
            once_mode,
            should_exit: false,
        }
    }

    fn acquire_capture_mem(&mut self, byte_size: usize) -> Option<ShmMem> {
        if let Some(pos) = self
            .capture_shm_pool
            .iter()
            .position(|m| m.size >= byte_size)
        {
            return Some(self.capture_shm_pool.swap_remove(pos));
        }
        ShmMem::new("umbriel-switcher-cap", byte_size)
    }

    fn return_capture_mem(&mut self, mem: Option<ShmMem>) {
        let Some(mem) = mem else {
            return;
        };
        if self.capture_shm_pool.len() < MAX_CONCURRENT_CAPTURES {
            self.capture_shm_pool.push(mem);
        } else if let Some((min_idx, min_mem)) = self
            .capture_shm_pool
            .iter()
            .enumerate()
            .min_by_key(|(_, m)| m.size)
        {
            if mem.size > min_mem.size {
                self.capture_shm_pool[min_idx] = mem;
            }
        }
    }

    fn show_overlay(&mut self, qh: &QueueHandle<Self>) {
        if self.overlay.is_some() {
            return;
        }
        let (Some(compositor), Some(layer_shell)) =
            (self.compositor.as_ref(), self.layer_shell.as_ref())
        else {
            eprintln!("umbriel-switcher: missing wl_compositor or zwlr_layer_shell_v1");
            return;
        };

        // 1. Enter submap FIRST over the direct Unix socket (~0.15ms) so rapid
        //    Copilot+<letter> chords are immediately protected from compositor binds.
        if self.cfg.suppress_compositor_binds {
            umbriel::enter_submap(&self.cfg.submap_name);
            self.submap_entered = true;
        }

        // 2. Fetch windows/workspaces/outputs directly over $UMBRIEL_SOCKET (~0.45ms total,
        //    zero subprocess forks, zero thread-spawn overhead).
        let windows = match umbriel::fetch_windows() {
            Ok(w) => w,
            Err(e) => {
                if self.submap_entered {
                    umbriel::reset_submap();
                    self.submap_entered = false;
                }
                eprintln!("umbriel-switcher: {e}");
                return;
            }
        };
        let workspaces = umbriel::fetch_workspaces().unwrap_or_default();
        let umb_outputs = umbriel::fetch_outputs().unwrap_or_default();

        // Determine active output name, scale, and usable area
        let active_out_name = windows
            .iter()
            .find(|w| w.active)
            .map(|w| w.output.clone())
            .or_else(|| {
                umb_outputs
                    .iter()
                    .find(|o| o.focused || o.active)
                    .map(|o| o.name.clone())
            })
            .or_else(|| umb_outputs.first().map(|o| o.name.clone()))
            .unwrap_or_default();

        let matched_wl_output = self
            .outputs
            .iter()
            .find(|o| !active_out_name.is_empty() && o.name == active_out_name)
            .or_else(|| self.outputs.first());

        let (usable_w, usable_h, scale) = {
            let umb_o = umb_outputs.iter().find(|o| o.name == active_out_name);
            let sc = matched_wl_output
                .map(|o| o.scale.max(1))
                .or_else(|| umb_o.map(|o| o.scale.round().max(1.0) as i32))
                .unwrap_or(1);
            let (uw, uh) = umb_o
                .and_then(|o| o.usable_area.as_ref())
                .map(|a| (a.width.max(640) as u32, a.height.max(400) as u32))
                .or_else(|| {
                    matched_wl_output.map(|o| {
                        let lw = if o.logical_w > 0 {
                            o.logical_w / sc as u32
                        } else {
                            1440
                        };
                        let lh = if o.logical_h > 0 {
                            o.logical_h / sc as u32
                        } else {
                            900
                        };
                        (lw.max(640), lh.max(400))
                    })
                })
                .unwrap_or((1440, 866));
            (uw, uh, sc)
        };

        let switcher = SwitcherState::from_umbriel(
            windows,
            &workspaces,
            &self.desktop,
            &self.mru,
            &self.cfg,
        );

        let layout = self
            .renderer
            .compute_layout(switcher.items.len(), usable_w, usable_h, &self.cfg);

        let surface = compositor.create_surface(qh, ());
        surface.set_buffer_scale(scale);

        let wl_out_ref = matched_wl_output.map(|o| &o.proxy);
        let layer_surface = layer_shell.get_layer_surface(
            &surface,
            wl_out_ref,
            zwlr_layer_shell_v1::Layer::Overlay,
            "umbriel-switcher".to_string(),
            qh,
            (),
        );
        layer_surface.set_size(layout.panel_w, layout.panel_h);
        layer_surface.set_anchor(zwlr_layer_surface_v1::Anchor::empty());
        layer_surface.set_exclusive_zone(-1);
        layer_surface.set_keyboard_interactivity(
            zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive,
        );

        let inhibitor = match (&self.shortcuts_inhibit_mgr, &self.seat) {
            (Some(mgr), Some(seat)) => Some(mgr.inhibit_shortcuts(&surface, seat, qh, ())),
            _ => None,
        };

        surface.commit();
        // Flush immediately so the compositor configures & grants keyboard focus right away!
        let _ = self.conn.flush();

        // Prune stale cached thumbnails for closed windows
        let alive: HashSet<&str> = switcher.items.iter().map(|w| w.id.as_str()).collect();
        self.thumbnails.retain(|id, _| alive.contains(id.as_str()));
        self.thumb_times.retain(|id, _| alive.contains(id.as_str()));
        self.renderer.retain_thumbnails(&alive);

        // Build prioritized capture queue (deferred until Frame 1 is painted and flushed!).
        let now = Instant::now();
        let mut missing = Vec::new();
        let mut active_win = Vec::new();
        let mut stale = Vec::new();
        for item in &switcher.items {
            if !self.thumbnails.contains_key(&item.id) {
                missing.push(item.id.clone());
            } else if item.active {
                active_win.push(item.id.clone());
            } else {
                let fresh = self
                    .thumb_times
                    .get(&item.id)
                    .map(|t| now.saturating_duration_since(*t) < THUMB_FRESH_TTL)
                    .unwrap_or(false);
                if !fresh {
                    stale.push(item.id.clone());
                }
            }
        }
        self.cancel_all_captures();
        self.pending_captures.clear();
        self.pending_captures.extend(missing);
        self.pending_captures.extend(active_win);
        self.pending_captures.extend(stale);

        self.hovered_card = None;
        self.switcher = Some(switcher);
        self.overlay = Some(OverlaySurface {
            surface,
            layer_surface,
            inhibitor,
            configured: false,
            first_frame_done: false,
            scale,
            layout,
            dirty: true,
        });
    }

    fn hide_overlay(&mut self, commit_selection: bool) {
        let target_id = if commit_selection {
            self.switcher
                .as_ref()
                .and_then(|s| s.selected_window())
                .map(|w| w.id.clone())
        } else {
            None
        };

        self.pending_captures.clear();
        self.cancel_all_captures();

        if let Some(ov) = self.overlay.take() {
            ov.destroy();
            // Flush destruction immediately so the HUD vanishes without waiting for IPC
            let _ = self.conn.flush();
        }
        self.switcher = None;
        self.hovered_card = None;

        if self.submap_entered {
            umbriel::reset_submap();
            self.submap_entered = false;
        }

        if let Some(id) = target_id {
            if let Err(e) = umbriel::focus_window(&id) {
                eprintln!("umbriel-switcher: {e}");
            }
        }

        if self.once_mode {
            self.should_exit = true;
        }
    }

    fn pump_captures(&mut self, qh: &QueueHandle<Self>) {
        // Never compete with Frame 1 presentation
        let ready_for_captures = self
            .overlay
            .as_ref()
            .map(|o| o.first_frame_done)
            .unwrap_or(false);
        if !ready_for_captures {
            return;
        }
        let (Some(src_mgr), Some(cap_mgr)) =
            (self.capture_src_mgr.as_ref(), self.capture_mgr.as_ref())
        else {
            self.pending_captures.clear();
            return;
        };

        while self.capture_jobs.len() < MAX_CONCURRENT_CAPTURES {
            let Some(win_id) = self.pending_captures.pop_front() else {
                break;
            };
            let Some(tl) = self.toplevels.values().find(|t| t.identifier == win_id) else {
                continue;
            };
            let source = src_mgr.create_source(&tl.handle, qh, ());
            let session = cap_mgr.create_session(
                &source,
                ext_image_copy_capture_manager_v1::Options::empty(),
                qh,
                (),
            );
            let sess_id = session.id();
            self.capture_jobs.insert(
                sess_id,
                CaptureJob {
                    window_id: win_id,
                    source,
                    session,
                    frame: None,
                    pool: None,
                    buffer: None,
                    mem: None,
                    width: 0,
                    height: 0,
                    shm_formats: Vec::new(),
                },
            );
        }
    }

    /// Launch captures for all window IDs immediately (used by offline `--dump-preview`).
    fn start_captures_all(&mut self, window_ids: &[String], qh: &QueueHandle<Self>) {
        self.cancel_all_captures();
        let (Some(src_mgr), Some(cap_mgr)) =
            (self.capture_src_mgr.as_ref(), self.capture_mgr.as_ref())
        else {
            return;
        };

        for win_id in window_ids {
            let Some(tl) = self.toplevels.values().find(|t| &t.identifier == win_id) else {
                continue;
            };
            let source = src_mgr.create_source(&tl.handle, qh, ());
            let session = cap_mgr.create_session(
                &source,
                ext_image_copy_capture_manager_v1::Options::empty(),
                qh,
                (),
            );
            let sess_id = session.id();
            self.capture_jobs.insert(
                sess_id,
                CaptureJob {
                    window_id: win_id.clone(),
                    source,
                    session,
                    frame: None,
                    pool: None,
                    buffer: None,
                    mem: None,
                    width: 0,
                    height: 0,
                    shm_formats: Vec::new(),
                },
            );
        }
    }

    fn cancel_all_captures(&mut self) {
        self.frame_to_session.clear();
        let drained: Vec<CaptureJob> = self.capture_jobs.drain().map(|(_, j)| j).collect();
        for mut job in drained {
            let mem = job.cleanup();
            self.return_capture_mem(mem);
        }
    }

    fn acquire_hud_slot(
        &mut self,
        pw: i32,
        ph: i32,
        stride: i32,
        byte_size: usize,
        qh: &QueueHandle<Self>,
    ) -> Option<usize> {
        let shm = self.shm.as_ref()?;

        // 1. Ideal fast path: free slot with exact dimensions (0 syscalls, 0 page faults!)
        if let Some(idx) = self
            .hud_shm_slots
            .iter()
            .position(|s| !s.busy && s.width == pw && s.height == ph)
        {
            return Some(idx);
        }

        // 2. Reuse a free slot whose dimensions changed (keep backing memfd if large enough!)
        if let Some(idx) = self.hud_shm_slots.iter().position(|s| !s.busy) {
            let slot = &mut self.hud_shm_slots[idx];
            slot.destroy_wayland_objs();
            if slot.mem.size < byte_size {
                let new_mem = ShmMem::new("umbriel-switcher-hud", byte_size)?;
                slot.mem = new_mem;
            }
            let pool = shm.create_pool(slot.mem.fd.as_fd(), slot.mem.size as i32, qh, ());
            let buffer = pool.create_buffer(0, pw, ph, stride, wl_shm::Format::Argb8888, qh, ());
            slot.pool = pool;
            slot.buffer = buffer;
            slot.width = pw;
            slot.height = ph;
            return Some(idx);
        }

        // 3. Allocate a new slot (double-buffering: up to 2-3 slots)
        let mem = ShmMem::new("umbriel-switcher-hud", byte_size)?;
        let pool = shm.create_pool(mem.fd.as_fd(), byte_size as i32, qh, ());
        let buffer = pool.create_buffer(0, pw, ph, stride, wl_shm::Format::Argb8888, qh, ());
        self.hud_shm_slots.push(ShmSlot {
            mem,
            pool,
            buffer,
            width: pw,
            height: ph,
            busy: false,
        });
        Some(self.hud_shm_slots.len() - 1)
    }

    fn render_if_dirty(&mut self, qh: &QueueHandle<Self>) {
        let (configured, dirty, scale, layout) = match self.overlay.as_ref() {
            Some(ov) => (ov.configured, ov.dirty, ov.scale, ov.layout.clone()),
            None => return,
        };
        if !configured || !dirty {
            return;
        }
        if self.shm.is_none() || self.switcher.is_none() {
            return;
        }

        let s = scale.max(1) as f32;
        let pw = ((layout.panel_w as f32 * s).round() as i32).max(1);
        let ph = ((layout.panel_h as f32 * s).round() as i32).max(1);
        let stride = pw * 4;
        let byte_size = (stride * ph) as usize;

        let Some(slot_idx) = self.acquire_hud_slot(pw, ph, stride, byte_size, qh) else {
            return;
        };

        // Render once into reusable HUD pixmap (zero heap alloc + zero full-HUD masks)
        // and swizzle straight into the persistent SHM slot.
        {
            let switcher = self.switcher.as_ref().unwrap();
            let pixmap = self.renderer.render_reused(
                switcher,
                &layout,
                &self.thumbnails,
                &mut self.desktop,
                self.hovered_card,
                scale,
                &self.cfg,
            );
            copy_pixmap_to_wl_argb8888(pixmap, &mut self.hud_shm_slots[slot_idx].mem.as_mut_slice()[..byte_size]);
        }

        self.hud_shm_slots[slot_idx].busy = true;
        if let Some(ov) = self.overlay.as_mut() {
            ov.surface.set_buffer_scale(scale);
            ov.surface
                .attach(Some(&self.hud_shm_slots[slot_idx].buffer), 0, 0);
            ov.surface.damage_buffer(0, 0, pw, ph);
            ov.surface.commit();
            ov.dirty = false;
            ov.first_frame_done = true;
        }
        // Flush immediately so Frame 1 (or keypress highlight) hits the compositor right away!
        let _ = self.conn.flush();
    }

    fn handle_key(&mut self, keycode: u32) {
        if self.overlay.is_none() {
            return;
        }
        let cols = self
            .overlay
            .as_ref()
            .map(|o| o.layout.cols as isize)
            .unwrap_or(1);

        match keycode {
            KEY_ESC => {
                if let Some(sw) = self.switcher.as_mut() {
                    sw.cancel();
                }
                self.hide_overlay(false);
            }
            KEY_ENTER | KEY_KPENTER => {
                self.hide_overlay(true);
            }
            KEY_BACKSPACE => {
                if let Some(sw) = self.switcher.as_mut() {
                    sw.selected = None;
                    sw.active_letter = None;
                    sw.unmatched_letter = None;
                }
                if let Some(ov) = self.overlay.as_mut() {
                    ov.dirty = true;
                }
            }
            KEY_TAB => {
                let delta = if self.shift_pressed { -1 } else { 1 };
                if let Some(sw) = self.switcher.as_mut() {
                    sw.move_selection(delta);
                }
                if let Some(ov) = self.overlay.as_mut() {
                    ov.dirty = true;
                }
            }
            KEY_LEFT | KEY_RIGHT | KEY_UP | KEY_DOWN => {
                // If user presses an arrow key while no window is selected in the HUD yet,
                // cancel the HUD, reset the submap, and pass the movement straight to Umbriel.
                let passthrough = !self.once_mode
                    && self.cfg.arrow_passthrough_when_unselected
                    && self
                        .switcher
                        .as_ref()
                        .map(|s| s.selected.is_none())
                        .unwrap_or(false);
                if passthrough {
                    let action = match (keycode, self.shift_pressed) {
                        (KEY_LEFT, false) => "window-focus-left",
                        (KEY_RIGHT, false) => "window-focus-right",
                        (KEY_UP, false) => "window-focus-or-workspace-up",
                        (KEY_DOWN, false) => "window-focus-or-workspace-down",
                        (KEY_LEFT, true) => "column-move-left",
                        (KEY_RIGHT, true) => "column-move-right",
                        (KEY_UP, true) => "window-move-or-workspace-up",
                        (KEY_DOWN, true) => "window-move-or-workspace-down",
                        _ => unreachable!(),
                    };
                    if let Some(sw) = self.switcher.as_mut() {
                        sw.cancel();
                    }
                    self.hide_overlay(false);
                    umbriel::run_action(action);
                    return;
                }

                let delta = match keycode {
                    KEY_LEFT => -1,
                    KEY_RIGHT => 1,
                    KEY_UP => -cols,
                    KEY_DOWN => cols,
                    _ => 0,
                };
                if let Some(sw) = self.switcher.as_mut() {
                    sw.move_selection(delta);
                }
                if let Some(ov) = self.overlay.as_mut() {
                    ov.dirty = true;
                }
            }
            other => {
                if let Some(&ch) = self.keymap.get(&other) {
                    if let Some(sw) = self.switcher.as_mut() {
                        sw.press_char(ch);
                    }
                    if let Some(ov) = self.overlay.as_mut() {
                        ov.dirty = true;
                    }
                }
            }
        }
    }
}

pub fn run_daemon(
    cfg: Config,
    once_mode: bool,
    stop_flag: Arc<AtomicBool>,
) -> Result<(), String> {
    let conn = Connection::connect_to_env()
        .map_err(|e| format!("failed to connect to Wayland display: {e}"))?;
    let display = conn.display();
    let mut event_queue: EventQueue<AppState> = conn.new_event_queue();
    let qh = event_queue.handle();

    let mut state = AppState::new(conn.clone(), cfg.clone(), once_mode);
    display.get_registry(&qh, ());
    event_queue
        .roundtrip(&mut state)
        .map_err(|e| format!("Wayland initial roundtrip failed: {e}"))?;
    // Second roundtrip to receive wl_output names/scales, wl_seat capabilities, and foreign toplevels
    event_queue
        .roundtrip(&mut state)
        .map_err(|e| format!("Wayland second roundtrip failed: {e}"))?;

    let input_monitor = if once_mode {
        None
    } else {
        Some(InputMonitor::spawn(
            cfg.trigger_key,
            cfg.hold_delay_ms,
            cfg.double_tap_window_ms,
        )?)
    };

    if once_mode {
        state.show_overlay(&qh);
        state.render_if_dirty(&qh);
    } else {
        eprintln!(
            "umbriel-switcher: daemon running (trigger={:?}, hold={}ms, double_tap={}ms, sort={:?})",
            cfg.trigger_key, cfg.hold_delay_ms, cfg.double_tap_window_ms, cfg.sort_mode
        );
    }

    loop {
        if stop_flag.load(Ordering::SeqCst) || state.should_exit {
            state.hide_overlay(false);
            let _ = event_queue.flush();
            break;
        }

        // Always read & dispatch pending Wayland events FIRST so any letter keypress
        // sitting in the socket is processed before an evdev CMD-release commits selection.
        if let Some(guard) = event_queue.prepare_read() {
            let mut pfd = libc::pollfd {
                fd: guard.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
            if rc > 0 && (pfd.revents & libc::POLLIN != 0) {
                let _ = guard.read();
            } else {
                drop(guard);
            }
        }
        event_queue
            .dispatch_pending(&mut state)
            .map_err(|e| format!("Wayland dispatch error: {e}"))?;

        // Drain any evdev trigger events
        if let Some(ref mon) = input_monitor {
            mon.drain_wake();
            while let Ok(ev) = mon.rx.try_recv() {
                match ev {
                    TriggerEvent::Show => {
                        state.show_overlay(&qh);
                    }
                    TriggerEvent::Release => {
                        if state.overlay.is_some() {
                            state.hide_overlay(true);
                        }
                    }
                }
            }
        }

        state.render_if_dirty(&qh);
        state.pump_captures(&qh);

        event_queue
            .dispatch_pending(&mut state)
            .map_err(|e| format!("Wayland dispatch error: {e}"))?;

        state.render_if_dirty(&qh);
        state.pump_captures(&qh);

        if let Err(e) = event_queue.flush() {
            return Err(format!("Wayland flush error: {e}"));
        }

        if stop_flag.load(Ordering::SeqCst) || state.should_exit {
            state.hide_overlay(false);
            let _ = event_queue.flush();
            break;
        }

        if let Some(guard) = event_queue.prepare_read() {
            let wl_fd = guard.connection_fd().as_raw_fd();
            let mut pfds = vec![libc::pollfd {
                fd: wl_fd,
                events: libc::POLLIN,
                revents: 0,
            }];
            if let Some(ref mon) = input_monitor {
                pfds.push(libc::pollfd {
                    fd: mon.wake_fd,
                    events: libc::POLLIN,
                    revents: 0,
                });
            }

            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, 250) };
            if rc > 0 && (pfds[0].revents & libc::POLLIN != 0) {
                if let Err(e) = guard.read() {
                    if !matches!(e, wayland_client::backend::WaylandError::Io(ref io) if io.kind() == std::io::ErrorKind::WouldBlock) {
                        return Err(format!("Wayland read error: {e}"));
                    }
                }
            } else {
                drop(guard);
            }
        }
    }

    Ok(())
}

/// Capture live thumbnails of all open Umbriel windows and render a preview PNG to `output_path`.
pub fn dump_preview_png(
    cfg: Config,
    output_path: &std::path::Path,
    select_char: Option<char>,
) -> Result<(), String> {
    let conn = Connection::connect_to_env()
        .map_err(|e| format!("failed to connect to Wayland display: {e}"))?;
    let display = conn.display();
    let mut event_queue: EventQueue<AppState> = conn.new_event_queue();
    let qh = event_queue.handle();

    let mut state = AppState::new(conn.clone(), cfg.clone(), true);
    display.get_registry(&qh, ());
    event_queue
        .roundtrip(&mut state)
        .map_err(|e| format!("roundtrip 1: {e}"))?;
    event_queue
        .roundtrip(&mut state)
        .map_err(|e| format!("roundtrip 2: {e}"))?;

    let windows = umbriel::fetch_windows()?;
    let workspaces = umbriel::fetch_workspaces().unwrap_or_default();
    let mut switcher = SwitcherState::from_umbriel(
        windows,
        &workspaces,
        &state.desktop,
        &state.mru,
        &cfg,
    );
    if let Some(ch) = select_char {
        switcher.press_char(ch);
    }

    let ids: Vec<String> = switcher.items.iter().map(|w| w.id.clone()).collect();
    state.start_captures_all(&ids, &qh);

    let deadline = Instant::now() + Duration::from_millis(1200);
    while !state.capture_jobs.is_empty() && Instant::now() < deadline {
        event_queue.flush().ok();
        if let Some(guard) = event_queue.prepare_read() {
            let mut pfd = libc::pollfd {
                fd: guard.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, 50) };
            if rc > 0 {
                let _ = guard.read();
            } else {
                drop(guard);
            }
        }
        event_queue.dispatch_pending(&mut state).ok();
    }

    let layout = state
        .renderer
        .compute_layout(switcher.items.len(), 1440, 866, &cfg);
    let pixmap = state.renderer.render(
        &switcher,
        &layout,
        &state.thumbnails,
        &mut state.desktop,
        None,
        2,
        &cfg,
    );

    pixmap
        .save_png(output_path)
        .map_err(|e| format!("failed to save PNG {}: {e}", output_path.display()))?;
    eprintln!(
        "umbriel-switcher: saved preview ({}x{}, {} thumbnails captured) to {}",
        pixmap.width(),
        pixmap.height(),
        state.thumbnails.len(),
        output_path.display()
    );
    Ok(())
}

// ---------- Wayland Dispatch implementations ----------

impl Dispatch<wl_buffer::WlBuffer, ()> for AppState {
    fn event(
        state: &mut Self,
        buffer: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_buffer::Event::Release) {
            let bid = buffer.id();
            for slot in &mut state.hud_shm_slots {
                if slot.buffer.id() == bid {
                    slot.busy = false;
                    break;
                }
            }
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for AppState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => {
                    state.compositor =
                        Some(registry.bind::<wl_compositor::WlCompositor, _, _>(name, version.min(6), qh, ()));
                }
                "wl_shm" => {
                    state.shm =
                        Some(registry.bind::<wl_shm::WlShm, _, _>(name, version.min(2), qh, ()));
                }
                "zwlr_layer_shell_v1" => {
                    state.layer_shell = Some(registry.bind::<zwlr_layer_shell_v1::ZwlrLayerShellV1, _, _>(
                        name,
                        version.min(4),
                        qh,
                        (),
                    ));
                }
                "wl_seat" => {
                    if state.seat.is_none() {
                        state.seat =
                            Some(registry.bind::<wl_seat::WlSeat, _, _>(name, version.min(9), qh, ()));
                    }
                }
                "wl_output" => {
                    let proxy =
                        registry.bind::<wl_output::WlOutput, _, _>(name, version.min(4), qh, ());
                    state.outputs.push(OutputInfo {
                        proxy,
                        name: String::new(),
                        scale: 1,
                        logical_w: 0,
                        logical_h: 0,
                    });
                }
                "ext_foreign_toplevel_list_v1" => {
                    state.toplevel_list = Some(
                        registry.bind::<ext_foreign_toplevel_list_v1::ExtForeignToplevelListV1, _, _>(
                            name,
                            version.min(1),
                            qh,
                            (),
                        ),
                    );
                }
                "ext_foreign_toplevel_image_capture_source_manager_v1" => {
                    state.capture_src_mgr = Some(registry.bind::<
                        ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1,
                        _,
                        _,
                    >(name, version.min(1), qh, ()));
                }
                "ext_image_copy_capture_manager_v1" => {
                    state.capture_mgr = Some(
                        registry.bind::<ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1, _, _>(
                            name,
                            version.min(1),
                            qh,
                            (),
                        ),
                    );
                }
                "zwp_keyboard_shortcuts_inhibit_manager_v1" => {
                    state.shortcuts_inhibit_mgr = Some(registry.bind::<
                        zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1,
                        _,
                        _,
                    >(name, version.min(1), qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for AppState {
    fn event(
        state: &mut Self,
        proxy: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(info) = state.outputs.iter_mut().find(|o| o.proxy.id() == proxy.id()) else {
            return;
        };
        match event {
            wl_output::Event::Name { name } => info.name = name,
            wl_output::Event::Scale { factor } => info.scale = factor.max(1),
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                ..
            } if flags.contains(wl_output::Mode::Current) => {
                info.logical_w = width.max(0) as u32;
                info.logical_h = height.max(0) as u32;
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for AppState {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            if caps.contains(wl_seat::Capability::Keyboard) && state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
            if caps.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                state.pointer = Some(seat.get_pointer(qh, ()));
            }
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for AppState {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap {
                format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1),
                fd,
                size,
            } => {
                let mut file = std::fs::File::from(fd);
                let mut buf = vec![0u8; size as usize];
                if file.read_exact(&mut buf).is_ok() {
                    if let Ok(text) = std::str::from_utf8(&buf) {
                        let parsed = parse_xkb_keymap(text.trim_end_matches('\0'));
                        if !parsed.is_empty() {
                            state.keymap = parsed;
                        }
                    }
                }
            }
            wl_keyboard::Event::Modifiers { mods_depressed, .. } => {
                // Bit 0 in XKB is Shift
                state.shift_pressed = (mods_depressed & 1) != 0;
            }
            wl_keyboard::Event::Key {
                key,
                state: WEnum::Value(wl_keyboard::KeyState::Pressed),
                ..
            } => {
                state.handle_key(key);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for AppState {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                surface_x,
                surface_y,
                ..
            }
            | wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                state.pointer_x = surface_x as f32;
                state.pointer_y = surface_y as f32;
                let new_hover = state.overlay.as_ref().and_then(|ov| {
                    ov.layout
                        .card_rects
                        .iter()
                        .position(|r| r.contains(state.pointer_x, state.pointer_y))
                });
                if new_hover != state.hovered_card {
                    state.hovered_card = new_hover;
                    if let Some(ov) = state.overlay.as_mut() {
                        ov.dirty = true;
                    }
                }
            }
            wl_pointer::Event::Leave { .. } => {
                if state.hovered_card.is_some() {
                    state.hovered_card = None;
                    if let Some(ov) = state.overlay.as_mut() {
                        ov.dirty = true;
                    }
                }
            }
            wl_pointer::Event::Button {
                button,
                state: WEnum::Value(wl_pointer::ButtonState::Pressed),
                ..
            } if button == BTN_LEFT => {
                if let Some(idx) = state.hovered_card {
                    if let Some(sw) = state.switcher.as_mut() {
                        sw.select_index(idx);
                    }
                    state.hide_overlay(true);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for AppState {
    fn event(
        state: &mut Self,
        layer_surface: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, .. } => {
                layer_surface.ack_configure(serial);
                if let Some(ov) = state.overlay.as_mut() {
                    ov.configured = true;
                    ov.dirty = true;
                }
            }
            zwlr_layer_surface_v1::Event::Closed => {
                state.hide_overlay(false);
            }
            _ => {}
        }
    }
}

impl Dispatch<ext_foreign_toplevel_list_v1::ExtForeignToplevelListV1, ()> for AppState {
    fn event(
        state: &mut Self,
        _: &ext_foreign_toplevel_list_v1::ExtForeignToplevelListV1,
        event: ext_foreign_toplevel_list_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel } = event {
            let id = toplevel.id();
            state.toplevels.insert(
                id,
                ForeignToplevel {
                    handle: toplevel,
                    identifier: String::new(),
                    app_id: String::new(),
                    title: String::new(),
                },
            );
        }
    }

    wayland_client::event_created_child!(AppState, ext_foreign_toplevel_list_v1::ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1, ()> for AppState {
    fn event(
        state: &mut Self,
        handle: &ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1,
        event: ext_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let oid = handle.id();
        match event {
            ext_foreign_toplevel_handle_v1::Event::Title { title } => {
                if let Some(t) = state.toplevels.get_mut(&oid) {
                    t.title = title;
                }
            }
            ext_foreign_toplevel_handle_v1::Event::AppId { app_id } => {
                if let Some(t) = state.toplevels.get_mut(&oid) {
                    t.app_id = app_id;
                }
            }
            ext_foreign_toplevel_handle_v1::Event::Identifier { identifier } => {
                if let Some(t) = state.toplevels.get_mut(&oid) {
                    t.identifier = identifier;
                }
            }
            ext_foreign_toplevel_handle_v1::Event::Closed => {
                if let Some(t) = state.toplevels.remove(&oid) {
                    state.thumbnails.remove(&t.identifier);
                    state.thumb_times.remove(&t.identifier);
                    state.renderer.remove_thumbnail(&t.identifier);
                    t.handle.destroy();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1, ()> for AppState {
    fn event(
        state: &mut Self,
        session: &ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let sid = session.id();
        match event {
            ext_image_copy_capture_session_v1::Event::BufferSize { width, height } => {
                if let Some(job) = state.capture_jobs.get_mut(&sid) {
                    job.width = width;
                    job.height = height;
                }
            }
            ext_image_copy_capture_session_v1::Event::ShmFormat {
                format: WEnum::Value(fmt),
            } => {
                if let Some(job) = state.capture_jobs.get_mut(&sid) {
                    job.shm_formats.push(fmt);
                }
            }
            ext_image_copy_capture_session_v1::Event::Done => {
                if state.shm.is_none() {
                    return;
                }
                let (width, height, fmt) = match state.capture_jobs.get(&sid) {
                    Some(job) => {
                        if job.frame.is_some() || job.width == 0 || job.height == 0 {
                            return;
                        }
                        let fmt = job.shm_formats.iter().copied().find(|f| {
                            matches!(f, wl_shm::Format::Xrgb8888 | wl_shm::Format::Argb8888)
                        });
                        match fmt {
                            Some(f) => (job.width, job.height, f),
                            None => {
                                if let Some(mut j) = state.capture_jobs.remove(&sid) {
                                    let mem = j.cleanup();
                                    state.return_capture_mem(mem);
                                }
                                state.pump_captures(qh);
                                return;
                            }
                        }
                    }
                    None => return,
                };

                let stride = width * 4;
                let byte_size = (stride as usize) * (height as usize);
                let Some(mem) = state.acquire_capture_mem(byte_size) else {
                    if let Some(mut j) = state.capture_jobs.remove(&sid) {
                        let m = j.cleanup();
                        state.return_capture_mem(m);
                    }
                    state.pump_captures(qh);
                    return;
                };

                let Some(shm) = state.shm.as_ref() else {
                    state.return_capture_mem(Some(mem));
                    return;
                };
                let Some(job) = state.capture_jobs.get_mut(&sid) else {
                    state.return_capture_mem(Some(mem));
                    return;
                };

                let pool = shm.create_pool(mem.fd.as_fd(), mem.size as i32, qh, ());
                let buffer = pool.create_buffer(
                    0,
                    width as i32,
                    height as i32,
                    stride as i32,
                    fmt,
                    qh,
                    (),
                );
                let frame = job.session.create_frame(qh, ());
                frame.attach_buffer(&buffer);
                frame.damage_buffer(0, 0, width as i32, height as i32);
                frame.capture();

                let fid = frame.id();
                job.pool = Some(pool);
                job.buffer = Some(buffer);
                job.mem = Some(mem);
                job.frame = Some(frame);
                state.frame_to_session.insert(fid, sid);
            }
            ext_image_copy_capture_session_v1::Event::Stopped => {
                if let Some(mut job) = state.capture_jobs.remove(&sid) {
                    if let Some(f) = &job.frame {
                        state.frame_to_session.remove(&f.id());
                    }
                    let mem = job.cleanup();
                    state.return_capture_mem(mem);
                }
                state.pump_captures(qh);
            }
            _ => {}
        }
    }
}

impl Dispatch<ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1, ()> for AppState {
    fn event(
        state: &mut Self,
        frame: &ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let fid = frame.id();
        match event {
            ext_image_copy_capture_frame_v1::Event::Ready => {
                if let Some(sid) = state.frame_to_session.remove(&fid) {
                    if let Some(mut job) = state.capture_jobs.remove(&sid) {
                        if let Some(ref mem) = job.mem {
                            if let Some(thumb) = downscale_bgrx_to_pixmap(
                                mem.as_slice(),
                                job.width,
                                job.height,
                                job.width * 4,
                                560,
                            ) {
                                let gen = state.next_thumb_gen;
                                state.next_thumb_gen = state.next_thumb_gen.wrapping_add(1);
                                state
                                    .thumbnails
                                    .insert(job.window_id.clone(), Thumbnail::new(thumb, gen));
                                state
                                    .thumb_times
                                    .insert(job.window_id.clone(), Instant::now());
                                if let Some(ov) = state.overlay.as_mut() {
                                    ov.dirty = true;
                                }
                            }
                        }
                        let mem = job.cleanup();
                        state.return_capture_mem(mem);
                    }
                    state.pump_captures(qh);
                }
            }
            ext_image_copy_capture_frame_v1::Event::Failed { .. } => {
                if let Some(sid) = state.frame_to_session.remove(&fid) {
                    if let Some(mut job) = state.capture_jobs.remove(&sid) {
                        let mem = job.cleanup();
                        state.return_capture_mem(mem);
                    }
                    state.pump_captures(qh);
                }
            }
            _ => {}
        }
    }
}

// Empty / no-op Dispatch impls for passive protocol objects
wayland_client::delegate_noop!(AppState: ignore wl_compositor::WlCompositor);
wayland_client::delegate_noop!(AppState: ignore wl_surface::WlSurface);
wayland_client::delegate_noop!(AppState: ignore wl_shm::WlShm);
wayland_client::delegate_noop!(AppState: ignore wl_shm_pool::WlShmPool);
wayland_client::delegate_noop!(AppState: ignore zwlr_layer_shell_v1::ZwlrLayerShellV1);
wayland_client::delegate_noop!(AppState: ignore ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1);
wayland_client::delegate_noop!(AppState: ignore ext_image_capture_source_v1::ExtImageCaptureSourceV1);
wayland_client::delegate_noop!(AppState: ignore ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1);
wayland_client::delegate_noop!(AppState: ignore zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1);
wayland_client::delegate_noop!(AppState: ignore zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1);

// ---------- Minimal pure-Rust XKB keymap parser (zero C dependencies) ----------

fn parse_xkb_keymap(keymap: &str) -> HashMap<u32, char> {
    let mut name_to_evdev: HashMap<String, u32> = HashMap::new();
    let mut evdev_to_char: HashMap<u32, char> = default_qwerty_map();

    let mut section = "";
    for raw_line in keymap.lines() {
        let line = raw_line.trim();
        if line.starts_with("xkb_keycodes") {
            section = "keycodes";
            continue;
        } else if line.starts_with("xkb_symbols") {
            section = "symbols";
            continue;
        } else if line.starts_with("xkb_") {
            section = "";
            continue;
        }

        if section == "keycodes" {
            // `<AD01> = 24;`
            if let (Some(lt), Some(gt)) = (line.find('<'), line.find('>')) {
                if gt > lt {
                    let kname = &line[lt..=gt];
                    if let Some((_, rhs)) = line[gt + 1..].split_once('=') {
                        let num_str = rhs.trim().trim_end_matches(';').trim();
                        if let Ok(xkb_code) = num_str.parse::<u32>() {
                            if xkb_code >= 8 {
                                name_to_evdev.insert(kname.to_string(), xkb_code - 8);
                            }
                        }
                    }
                }
            }
        } else if section == "symbols" && line.starts_with("key ") {
            // `key <AD06> { [ y, Y ] };`
            if let (Some(lt), Some(gt)) = (line.find('<'), line.find('>')) {
                if gt > lt {
                    let kname = &line[lt..=gt];
                    if let Some(&evdev_code) = name_to_evdev.get(kname) {
                        if let Some(lb) = line[gt + 1..].find('[') {
                            let after = &line[gt + 1 + lb + 1..];
                            let first_sym = after
                                .split([',', ']'])
                                .next()
                                .unwrap_or("")
                                .trim();
                            if first_sym.len() == 1 {
                                let ch = first_sym.chars().next().unwrap();
                                if ch.is_ascii_alphanumeric() {
                                    evdev_to_char.insert(evdev_code, ch.to_ascii_lowercase());
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    evdev_to_char
}

fn default_qwerty_map() -> HashMap<u32, char> {
    let pairs: &[(u32, char)] = &[
        (2, '1'), (3, '2'), (4, '3'), (5, '4'), (6, '5'),
        (7, '6'), (8, '7'), (9, '8'), (10, '9'), (11, '0'),
        (16, 'q'), (17, 'w'), (18, 'e'), (19, 'r'), (20, 't'),
        (21, 'y'), (22, 'u'), (23, 'i'), (24, 'o'), (25, 'p'),
        (30, 'a'), (31, 's'), (32, 'd'), (33, 'f'), (34, 'g'),
        (35, 'h'), (36, 'j'), (37, 'k'), (38, 'l'),
        (44, 'z'), (45, 'x'), (46, 'c'), (47, 'v'), (48, 'b'),
        (49, 'n'), (50, 'm'),
    ];
    pairs.iter().copied().collect()
}
