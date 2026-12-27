//! Quick Mirror: selecting the tab alone never opens the camera.

mod camera;

use camera::Preview;
use windows::Win32::Foundation::{E_ACCESSDENIED, E_INVALIDARG};
use windows::Win32::UI::Input::KeyboardAndMouse::{VIRTUAL_KEY, VK_ESCAPE, VK_RETURN, VK_SPACE};
use windows::Win32::Graphics::Direct2D::Common::{D2D_SIZE_U, D2D1_ALPHA_MODE_IGNORE, D2D1_PIXEL_FORMAT};
use windows::Win32::Graphics::Direct2D::{D2D1_BITMAP_PROPERTIES1, ID2D1Bitmap1};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::core::Result;

use crate::config::Rgba;
use crate::events::AppEvent;
use crate::i18n::tr;
use crate::layout::RectF;
use crate::panels::{Ctx, Panel, PanelId};
use crate::ui::hit::{Action, HitRegion};
use crate::ui::painter::{Align, Painter, TextStyle};

#[derive(Default)]
pub struct MirrorPanel {
    preview: Option<Preview>,
    image: Option<ID2D1Bitmap1>,
    error: Option<&'static str>,
}

impl MirrorPanel {
    fn stop(&mut self) {
        *self = Self::default();
    }

    fn toggle(&mut self) {
        if self.preview.is_some() {
            self.stop();
        } else {
            self.error = None;
            self.preview = Some(Preview::new(camera::start()));
        }
    }

    fn refresh(&mut self, p: &Painter) -> Result<()> {
        let Some(preview) = &mut self.preview else { return Ok(()) };
        let Some(frame) = preview.next()? else { return Ok(()) };
        if let Some(image) = &self.image {
            // A reader always produces the size requested at startup.
            unsafe { image.CopyFromMemory(None, frame.pixels.as_ptr().cast(), frame.width * 4)? };
        } else {
            self.image = Some(upload(p, frame.width, frame.height, &frame.pixels)?);
        }
        Ok(())
    }
}

impl Panel for MirrorPanel {
    fn id(&self) -> PanelId { PanelId::Mirror }
    fn on_open(&mut self, _: &mut Ctx) {}
    fn on_close(&mut self, _: &mut Ctx) { self.stop(); }
    fn on_visibility(&mut self, visible: bool) {
        if !visible { self.stop(); }
    }
    fn tick_ms(&self) -> Option<u32> { self.preview.as_ref().map(|_| 50) }
    fn on_event(&mut self, _: &AppEvent, _: &mut Ctx) -> bool { false }
    fn on_action(&mut self, a: &Action, _: &mut Ctx) -> bool {
        if *a != Action::ToggleMirror { return false; }
        self.toggle();
        true
    }
    fn on_key(&mut self, key: VIRTUAL_KEY, _: &mut Ctx) -> bool {
        match key {
            VK_ESCAPE if self.preview.is_some() => self.stop(),
            VK_RETURN | VK_SPACE => self.toggle(),
            _ => return false,
        }
        true
    }

    fn draw(&mut self, p: &mut Painter, area: RectF, hits: &mut Vec<HitRegion>) {
        if let Err(e) = self.refresh(p) {
            self.stop();
            self.error = Some(if e.code() == E_ACCESSDENIED {
                k!("Allow camera access in Windows Settings.")
            } else {
                k!("Camera unavailable. Check the connection and permissions.")
            });
        }
        let (status, label) = match (self.error, &self.preview, &self.image) {
            (Some(reason), _, _) => (tr(reason), tr("Try again")),
            (_, None, _) => (tr("Quick Mirror"), tr("Turn on camera")),
            (_, Some(_), None) => (tr("Starting camera…"), tr("Cancel")),
            _ => (tr("Camera on"), tr("Turn off camera")),
        };
        let mut side = area;
        if let Some(image) = &self.image {
            let size = unsafe { image.GetSize() };
            let w = (area.w * 0.58).min(area.h * size.width / size.height);
            let h = w * size.height / size.width;
            let rect = RectF { x: area.x, y: area.y + (area.h - h) / 2.0, w, h };
            p.reflected_image(image, rect, 12.0);
            side.x += w + 10.0;
            side.w -= w + 10.0;
        }
        controls(p, side, hits, status, label);
    }
}

fn controls(p: &mut Painter, area: RectF, hits: &mut Vec<HitRegion>, status: &str, label: &str) {
    let ink = p.theme.text;
    let style = TextStyle { color: ink, weight: 600, align: Align::Center, ..Default::default() };
    let mid = area.y + area.h / 2.0;
    let w = (p.text_width(label, &style).ceil() + 36.0).max(118.0).min(area.w);
    let rect = RectF { x: area.x + (area.w - w) / 2.0, y: mid + 6.0, w, h: 36.0 };
    p.text(status, RectF { y: mid - 48.0, h: 50.0, ..area }, &TextStyle { ellipsis: false, ..style });
    p.round_rect(rect, 10.0, Rgba(ink.0, ink.1, ink.2, 0x22));
    p.text(label, rect, &style);
    hits.push(HitRegion { rect, action: Action::ToggleMirror, drag: false });
}

fn upload(p: &Painter, w: u32, h: u32, bytes: &[u8]) -> Result<ID2D1Bitmap1> {
    let format = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE },
        dpiX: 96.0, dpiY: 96.0, ..Default::default()
    };
    if w == 0 || h == 0 || w > 480 || h > 480 || bytes.len() != (w * h * 4) as usize { return Err(E_INVALIDARG.into()); }
    unsafe { p.ctx.CreateBitmap(D2D_SIZE_U { width: w, height: h }, Some(bytes.as_ptr().cast()), w * 4, &format) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::painter::shot;

    #[test]
    fn opening_the_tab_offers_one_camera_button_without_starting_a_timer() {
        let mut panel = MirrorPanel::default();
        let dev = shot::device();
        let mut hits = Vec::new();
        let area = RectF { x: 16.0, y: 46.0, w: 464.0, h: 198.0 };
        shot::drawn(&dev, (496, 260), 1.0, (0, 0), crate::config::Rgba(0, 0, 0, 255), |p| panel.draw(p, area, &mut hits));
        assert_eq!(panel.tick_ms(), None);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].action, Action::ToggleMirror);
        let r = hits[0].rect;
        assert!(area.contains(r.x, r.y) && area.contains(r.x + r.w - 1.0, r.y + r.h - 1.0));
    }

    #[test]
    fn the_camera_picture_is_flipped_exactly_once_in_both_directions() {
        let dev = shot::device();
        let black = Rgba(0, 0, 0, 255);
        for rtl in [false, true] {
            let result = shot::drawn(&dev, (80, 40), 1.0, (0, 0), black, |p| {
                if rtl { p.mirror(80.0); }
                let mut pixels = vec![0u8; 40 * 40 * 4];
                for (n, pixel) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    pixel[if n % 40 < 20 { 0 } else { 2 }] = 255;
                    pixel[3] = 255;
                }
                let image = upload(p, 40, 40, &pixels).unwrap();
                p.reflected_image(&image, RectF { x: 0.0, y: 0.0, w: 40.0, h: 40.0 }, 10.0);
            });
            let left = 4 * (80 * 20 + if rtl { 50 } else { 10 });
            assert_eq!(&result[left..left + 4], &[0, 0, 255, 255]);
            assert_eq!(&result[left + 80..left + 84], &[255, 0, 0, 255]);
        }
    }

    #[test]
    fn hiding_the_island_cancels_a_pending_start_without_resuming() {
        let mut panel = MirrorPanel { preview: Some(Preview::new(std::future::pending())), ..Default::default() };
        assert!(panel.tick_ms().is_some());
        panel.on_visibility(false);
        assert!(panel.preview.is_none());
        panel.on_visibility(true);
        assert_eq!(panel.tick_ms(), None);
    }

    #[test]
    fn cancelling_before_the_first_draw_drops_the_pending_start() {
        let mut panel = MirrorPanel::default();
        panel.toggle();
        assert!(panel.tick_ms().is_some());
        panel.toggle();
        assert!(panel.preview.is_none() && panel.image.is_none());
        assert_eq!(panel.tick_ms(), None);
    }

    #[test]
    fn a_denied_request_offers_a_retry_and_does_not_poll() {
        let mut panel = MirrorPanel {
            preview: Some(Preview::new(std::future::ready(Err(E_ACCESSDENIED.into())))),
            ..Default::default()
        };
        let mut hits = Vec::new();
        let area = RectF { x: 0.0, y: 0.0, w: 464.0, h: 198.0 };
        shot::drawn(&shot::device(), (464, 198), 1.0, (0, 0), Rgba(0, 0, 0, 255), |p| panel.draw(p, area, &mut hits));
        assert!(panel.error.is_some());
        assert_eq!(panel.tick_ms(), None);
        assert_eq!(hits[0].action, Action::ToggleMirror);
        panel.stop();
        assert!(panel.error.is_none());
    }

    #[test]
    #[ignore = "draws examples with a landscape instead of a real webcam"]
    fn picture_quick_mirror() {
        let names = crate::config::with_panel(&crate::config::Config::default().panels, "mirror");
        let ids = crate::panels::panel_order(&names);
        let island = crate::config::IslandCfg::default();
        let width = std::env::var("NP_WIDTH").ok().and_then(|s| s.parse().ok()).unwrap_or(island.expanded_w) as u32;
        let width = width - 2 * crate::layout::shoulder_dip(&island, crate::layout::SizeClass::Expanded) as u32;
        for name in ["mirror-off", "mirror-starting", "mirror-preview", "mirror-denied"] {
            shot::clear(name, width, 260, |p| {
                let mut hits = Vec::new();
                let full = RectF { x: 0.0, y: 0.0, w: width as f32, h: 260.0 };
                let area = crate::ui::tabs::draw_tabs(p, full, &ids, PanelId::Mirror, &mut hits);
                let dot = crate::ui::tabs::tab_dot_rect(full, ids.len(), ids.len() - 1, None);
                p.round_rect(dot, 1.0, p.theme.text);
                let mut panel = MirrorPanel::default();
                if name == "mirror-preview" || name == "mirror-starting" {
                    panel.preview = Some(Preview::new(std::future::pending()));
                    if name == "mirror-preview" { panel.image = Some(shot::landscape(p, 480, 270, 1)); }
                } else if name == "mirror-denied" {
                    panel.preview = Some(Preview::new(std::future::ready(Err(E_ACCESSDENIED.into()))));
                }
                panel.draw(p, area, &mut hits);
                assert_eq!(hits.last().unwrap().action, Action::ToggleMirror);
                panel.on_visibility(false);
                assert!(panel.preview.is_none() && panel.image.is_none());
            });
        }
    }
}
