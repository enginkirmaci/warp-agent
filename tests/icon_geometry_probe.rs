//! The 16 px icons must stay legible, and legibility at 16 px is geometry.
//!
//! The attach glyph shipped as Lucide's paperclip: one path of four curves, two
//! of them nestled inside the others, at a 1.9 stroke on a 24 grid. At 16 px
//! that is a 1.26 px stroke over curves two pixels apart — the whole glyph
//! falls into the anti-aliasing and reads as a smudge, which is what a person
//! reported from a screenshot. The icons that *do* read at this size (the plug,
//! the branch, the doc) are a handful of thick, widely separated strokes.
//!
//! A raster measure would be the honest one and the wrong one here: the
//! project's CI installs no SVG renderer, so a probe that shelled out to one
//! would skip itself on every run and pin nothing.
//!
//! The weight was **not** the difference, and the probe says so: the plug, the
//! branch and the doc all carry the same 1.9 stroke, which is 1.26 px at
//! 16 px. What made the paperclip a smudge was drawing four curves where two
//! of them nest inside the other two — curves two pixels apart, each 1.26 px
//! wide. The siblings are three or four *separated* strokes with air between
//! them, so they survive the same weight.

use std::path::Path;

/// The size the composer draws the attach glyph at: `fonts.icon_small`.
const DRAWN_PX: f32 = 16.;
/// The icons that read at 16 px, and the one that has to keep up with them.
const GLYPHS: &[&str] = &["icon-paperclip", "icon-plug", "icon-branch", "icon-doc"];

fn icon_source(name: &str) -> String {
    let path = Path::new("assets/icons").join(format!("{name}.svg"));
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{} is an asset: {error}", path.display()))
}

fn stroke_width(svg: &str) -> f32 {
    let at = svg
        .find("stroke-width=\"")
        .unwrap_or_else(|| panic!("the glyph states its stroke"))
        + "stroke-width=\"".len();
    let rest = &svg[at..];
    let end = rest.find('"').expect("a terminated attribute");
    rest[..end].parse().expect("a number")
}

/// Strokes the glyph draws: one per `<path>`, since each one is a separate
/// pen-down at this vocabulary.
fn stroke_count(svg: &str) -> usize {
    svg.matches("<path").count()
}

#[gpui_kit::gpui::test]
fn the_small_glyphs_are_separated_strokes(_cx: &mut gpui::TestAppContext) {
    // The attach glyph has to keep its own weight: this icon was a smudge, and
    // the two strokes it now draws are what pulled it apart at 16 px.
    let attach = icon_source("icon-paperclip");
    assert!(
        stroke_count(&attach) >= 2,
        "the attach glyph is separate strokes, not one dense path ({} path)",
        stroke_count(&attach),
    );

    // The weight band is the family's, and every glyph on the composer row is
    // in it — the paperclip included, or it would read louder than the plug
    // beside it.
    let scale = DRAWN_PX / 24.;
    for name in GLYPHS {
        let svg = icon_source(name);
        let width = stroke_width(&svg) * scale;
        assert!(
            (1.15..=2.2).contains(&width),
            "{name} is drawn at the family's weight ({width:.2} px at {DRAWN_PX} px)",
        );
    }
}
