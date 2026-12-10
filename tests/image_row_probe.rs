//! An image in the transcript is a row in the tile's column: it stays inside
//! the card it is drawn in, and a press on it opens the full view.
//!
//! `an_image_stays_inside_its_card` draws six intrinsic sizes across three
//! window widths and reads the laid-out boxes: the picture's band is the card's
//! content width, never taller than 240 px, and never outside its card. The
//! other two press the picture and read the overlay the window mounts — and
//! that Escape and the backdrop take it down again.

use gpui::{Bounds, TestAppContext, VisualTestContext, px};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Mutex;
use warp_agent::store::{ChatItem, Store};
use warp_agent::ui::window::WarpWindow;

static HOME_LOCK: Mutex<()> = Mutex::new(());

struct HomeGuard {
    home: PathBuf,
    old_home: Option<OsString>,
    old_profile: Option<OsString>,
}

impl HomeGuard {
    fn new(name: &str) -> Self {
        let home =
            std::env::temp_dir().join(format!("warp-agent-probe-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).expect("scratch home");
        let old_home = std::env::var_os("HOME");
        let old_profile = std::env::var_os("USERPROFILE");
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::set_var("USERPROFILE", &home);
        }
        Self {
            home,
            old_home,
            old_profile,
        }
    }
}

impl Drop for HomeGuard {
    fn drop(&mut self) {
        unsafe {
            match &self.old_home {
                Some(value) => std::env::set_var("HOME", value),
                None => std::env::remove_var("HOME"),
            }
            match &self.old_profile {
                Some(value) => std::env::set_var("USERPROFILE", value),
                None => std::env::remove_var("USERPROFILE"),
            }
        }
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn draw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| drop(window.draw(cx)));
}

/// A PNG of the given size, in a colour that is not the window's.
fn png(width: u32, height: u32) -> Vec<u8> {
    let image = image::RgbaImage::from_pixel(width, height, image::Rgba([90, 130, 210, 255]));
    let mut bytes = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut bytes, image::ImageFormat::Png)
        .expect("encode the probe png");
    bytes.into_inner()
}

fn window_with_image<'a>(
    cx: &'a mut TestAppContext,
    home: &HomeGuard,
    width: u32,
    height: u32,
) -> (gpui::Entity<WarpWindow>, &'a mut VisualTestContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });

    let workspace = home.home.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let folder = workspace.to_string_lossy().to_string();
    let store = cx.update(Store::for_probe);
    store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
        let items = vec![ChatItem::Image {
            key: "local0".into(),
            file_name: "wide.png".into(),
            png: std::sync::Arc::new(png(width, height)),
            created_ms: 1,
        }];
        let key = store.seed_probe_tile(&folder, "probe-chat", "Probe chat", items, false, cx);
        store.focus_tile(&key, cx);
    });

    let (window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);
    draw(cx);
    (window, cx)
}

fn inside(inner: Bounds<gpui::Pixels>, outer: Bounds<gpui::Pixels>) -> bool {
    let slack = px(0.5);
    inner.left() >= outer.left() - slack
        && inner.right() <= outer.right() + slack
        && inner.top() >= outer.top() - slack
        && inner.bottom() <= outer.bottom() + slack
}

#[gpui_kit::gpui::test]
fn an_image_stays_inside_its_card(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // wide, tall, tiny and huge: the band is the column's width and at most
    // the picture's own height or 240, whatever the intrinsic size.
    for (iw, ih, win) in [
        (1600u32, 900u32, None),
        (2560, 1440, None),
        (2560, 1440, Some(900.)),
        (4000, 3000, Some(700.)),
        (900, 1600, Some(900.)),
        (64, 48, None),
    ] {
        let home = HomeGuard::new("image-row");
        let (_window, cx) = window_with_image(cx, &home, iw, ih);
        if let Some(width) = win {
            cx.simulate_resize(gpui::size(px(width), px(1000.)));
            draw(cx);
        }
        draw(cx);

        let card = cx.debug_bounds("image-card").expect("the image card draws");
        let thumb = cx
            .debug_bounds("image-thumb")
            .expect("the image element draws");
        assert!(
            inside(thumb, card),
            "img {iw}x{ih} win {win:?}: the picture stays inside its card: \
             thumb {thumb:?}, card {card:?}"
        );
        assert!(
            thumb.size.height.as_f32() <= 240.5,
            "img {iw}x{ih} win {win:?}: the band never passes 240 px: {thumb:?}"
        );
        assert!(
            (thumb.size.width.as_f32() - (card.size.width.as_f32() - 16.)).abs() <= 1.5,
            "img {iw}x{ih} win {win:?}: the band is the card's content width: \
             thumb {thumb:?}, card {card:?}"
        );
    }
}

/// A press on the picture opens it over the whole window, and Escape (or a
/// press on the backdrop) closes it.
#[gpui_kit::gpui::test]
fn a_press_opens_the_picture_at_full_size(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("image-preview");
    let (_window, cx) = window_with_image(cx, &home, 1600, 900);

    assert!(
        cx.debug_bounds("image-preview").is_none(),
        "nothing is open before the press"
    );
    let thumb = cx
        .debug_bounds("image-thumb")
        .expect("the image row draws its band");
    cx.simulate_click(thumb.center(), gpui::Modifiers::default());
    draw(cx);
    draw(cx);

    let overlay = cx
        .debug_bounds("image-preview")
        .expect("a press on the picture raises the full view");
    let viewport = cx.update(|window, _| window.viewport_size());
    assert!(
        (overlay.size.width.as_f32() - viewport.width.as_f32()).abs() <= 1.5
            && (overlay.size.height.as_f32() - viewport.height.as_f32()).abs() <= 1.5,
        "the full view covers the window: overlay {overlay:?}, viewport {viewport:?}"
    );

    cx.simulate_keystrokes("escape");
    draw(cx);
    assert!(
        cx.debug_bounds("image-preview").is_none(),
        "Escape takes the full view down"
    );
}

/// A press on the backdrop (outside the picture) closes the full view too.
#[gpui_kit::gpui::test]
fn the_backdrop_closes_the_full_view(cx: &mut TestAppContext) {
    let _lock = HOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = HomeGuard::new("image-preview-backdrop");
    let (_window, cx) = window_with_image(cx, &home, 1600, 900);
    let thumb = cx
        .debug_bounds("image-thumb")
        .expect("the image band draws");
    cx.simulate_click(thumb.center(), gpui::Modifiers::default());
    draw(cx);
    draw(cx);
    let overlay = cx
        .debug_bounds("image-preview")
        .expect("the press raises the full view");
    // a corner press: the picture is centred, so the corner is backdrop
    let corner = gpui::point(overlay.left() + px(4.), overlay.top() + px(4.));
    cx.simulate_click(corner, gpui::Modifiers::default());
    draw(cx);
    assert!(
        cx.debug_bounds("image-preview").is_none(),
        "the backdrop takes the full view down"
    );
}
