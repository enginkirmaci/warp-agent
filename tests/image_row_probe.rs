//! An image in the transcript is a row in the tile's column: it stays inside
//! the card it is drawn in, and a press on it opens the full view.
//!
//! `an_image_stays_inside_its_card` draws six intrinsic sizes across three
//! window widths and reads the laid-out boxes: the picture's band is the card's
//! content width, never taller than 240 px, and never outside its card. The
//! other two press the picture and read the overlay the window mounts — and
//! that Escape and the backdrop take it down again.

mod client_support;
use client_support::runtime::HomeGuard;

use gpui::{Bounds, TestAppContext, VisualTestContext, px};
use warp_agent::store::{AttachmentItem, ChatItem};
use warp_agent::ui::window::WarpWindow;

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
    let store = home.attach(cx);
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

#[gpui_kit::gpui::test]
fn a_user_message_wraps_its_attachments_in_its_bubble(cx: &mut TestAppContext) {
    let home = HomeGuard::new("user-attachment-bubble");
    cx.update(|cx| {
        gpui_kit::init(cx);
        let fonts = warp_agent::theme::active_tokens();
        warp_agent::theme::apply_kit_theme(warp_agent::theme::accent_colors(), &fonts, cx);
    });
    let workspace = home.home.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace folder");
    let folder = workspace.to_string_lossy().to_string();
    let store = home.attach(cx);
    store.update(cx, |store, cx| {
        store.add_workspace(&folder, cx);
        let items = vec![ChatItem::UserMessage {
            key: 0,
            text: "hata".into(),
            created_ms: 1,
            attachments: vec![
                AttachmentItem {
                    file_name: "ref.png".into(),
                    mime: "image/png".into(),
                    data: std::sync::Arc::new(png(320, 180)),
                    key: 1,
                },
                AttachmentItem {
                    file_name: "notlar.txt".into(),
                    mime: "text/plain".into(),
                    data: std::sync::Arc::new(b"notlar".to_vec()),
                    key: 2,
                },
            ],
        }];
        let key = store.seed_probe_tile(&folder, "probe-chat", "Probe chat", items, false, cx);
        store.focus_tile(&key, cx);
    });
    let (_window, cx) = cx.add_window_view(|_, cx| WarpWindow::new(store.clone(), cx));
    draw(cx);
    draw(cx);

    let bubble = cx.debug_bounds("bubble-user").expect("user bubble draws");
    let thumb = cx
        .debug_bounds("user-attachment-image")
        .expect("the image attachment draws inside the bubble");
    assert!(
        inside(thumb, bubble),
        "the thumbnail stays inside the user bubble: thumb {thumb:?}, bubble {bubble:?}"
    );
    let file = cx
        .debug_bounds("user-attachment-file")
        .expect("the non-image attachment draws its file chip");
    assert!(
        inside(file, bubble),
        "the file chip stays inside the user bubble: file {file:?}, bubble {bubble:?}"
    );
    let text = cx.debug_bounds("text-user").expect("the prompt text draws");
    assert!(
        inside(text, bubble),
        "the prompt text stays inside the user bubble: text {text:?}, bubble {bubble:?}"
    );

    cx.simulate_click(thumb.center(), gpui::Modifiers::default());
    draw(cx);
    draw(cx);
    assert!(
        cx.debug_bounds("image-preview").is_some(),
        "a press on a bubble thumbnail opens the full-size image"
    );
}

/// The bytes handed to gpui are BGRA, not RGBA: without the channel swap a
/// red mark in an attached screenshot draws blue-purple in the composer, its
/// bubble, and the full-size preview alike.
#[test]
fn an_image_keeps_its_red_channel_when_handed_to_gpui() {
    let source = image::RgbaImage::from_pixel(1, 1, image::Rgba([220, 40, 60, 255]));
    let mut bytes = std::io::Cursor::new(Vec::new());
    source
        .write_to(&mut bytes, image::ImageFormat::Png)
        .expect("encode the probe png");
    let decoded = warpui_kit_core::decode_png_render(bytes.get_ref()).expect("decode the png");
    assert_eq!(
        decoded.as_bytes(0).expect("frame bytes"),
        &[60, 40, 220, 255],
        "a red pixel arrives in gpui's BGRA order"
    );
}
