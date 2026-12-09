//! Three glyphs a person could not read, and the geometry that made them
//! unreadable.
//!
//! The rule these pins encode was learned twice, the hard way. A glyph survives
//! 16 px when its ink is a **few strokes with air between them**; it does not
//! survive when the strokes crowd each other, when a solid body has no interior
//! structure, or when a curve only draws a sixth of the circle it names. The
//! weight is not the lever: the plug, the branch and the doc — the glyphs that
//! always read — carry the same 1.9 stroke, which is 1.26 px at 16 px.
//!
//! This probe pins **structure**, not legibility. Legibility was settled by
//! rasterising each candidate at 16, 18 and 20 px against the real palette and
//! reading the result. CI installs no SVG renderer, so a probe that shelled out
//! to one would skip itself on every run and pin nothing; what a probe *can*
//! hold is the shape of the defect, so a revert to the old geometry goes red.
//!
//! The first version of this file claimed the pencil had to be a **filled**
//! body, and that claim was the bug: a solid diagonal lozenge has no interior
//! detail at 16 px, so it reads as a bar of paint with no way to tell which end
//! is the point. The outline is the fix, and the old assertion had to go.

use std::path::Path;

/// The attach glyph is drawn at `fonts.icon_small`, the meta row at
/// `fonts.icon_medium`; the band below is the one both must sit in at 16 px.
const DRAWN_PX: f32 = 16.;
/// The three a person reported, plus the neighbours they are read beside.
///
/// The meta row is drawn at `icon_medium` (18 px at the default scale) and the
/// composer at `icon_small` (16), so a glyph that only reports one of the two
/// would be the loud one on the row where it does not fit.
///
/// `icon-folder-plus` sits in the sidebar's action column beside the new-chat
/// pluses at 16 px, and it carries more ink than any of them — the folder
/// outline plus a cross — so it is the one most able to read louder than its
/// neighbours.
const GLYPHS: &[&str] = &[
    "icon-paperclip",
    "icon-edit",
    "icon-reprompt",
    "icon-plug",
    "icon-branch",
    "icon-doc",
    "icon-folder-plus",
];
/// The re-prompt is a circle, so its arc has to be most of one. The glyph it
/// replaced drew 144°, which reads as a squiggle rather than as a reload.
const REPROMPT_MIN_SHARE_DEG: f32 = 250.;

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

/// The `d` attributes, in document order: one per `<path>`.
fn path_data(svg: &str) -> Vec<String> {
    svg.split("d=\"")
        .skip(1)
        .map(|rest| rest[..rest.find('"').expect("a terminated attribute")].to_string())
        .collect()
}

/// One `a`/`A` command, with the point the pen was at when it started.
struct Arc {
    from: (f32, f32),
    to: (f32, f32),
    radius: f32,
    large: bool,
}

impl Arc {
    /// How much of the circle this arc draws, in degrees.
    ///
    /// The chord fixes it: half the chord over the radius is the sine of half
    /// the *minor* arc, and the large-arc flag picks the other side of the
    /// circle. Both our arcs sit on one circle, so this is exact.
    fn share_deg(&self) -> f32 {
        let chord = ((self.to.0 - self.from.0).powi(2) + (self.to.1 - self.from.1).powi(2)).sqrt();
        let half = (chord / 2. / self.radius).clamp(0., 1.).asin().to_degrees();
        let minor = 2. * half;
        if self.large { 360. - minor } else { minor }
    }
}

/// One path-data token: a command letter or a number, since SVG writes them
/// flush together (`M6.5 20V9.5` is three tokens, not two).
#[derive(Debug)]
enum Token {
    Command(char),
    Number(f32),
}

fn tokenize(data: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut number = String::new();
    let flush = |number: &mut String, tokens: &mut Vec<Token>| {
        if !number.is_empty() {
            tokens.push(Token::Number(
                number
                    .parse()
                    .unwrap_or_else(|error| panic!("a number in {number:?}: {error}")),
            ));
            number.clear();
        }
    };
    for character in data.chars() {
        if character.is_ascii_alphabetic() {
            flush(&mut number, &mut tokens);
            tokens.push(Token::Command(character));
        } else if character.is_ascii_digit() || character == '.' {
            number.push(character);
        } else if character == '-' {
            // a sign always starts a number; the gap before it is the separator
            flush(&mut number, &mut tokens);
            number.push('-');
        } else {
            flush(&mut number, &mut tokens);
        }
    }
    flush(&mut number, &mut tokens);
    tokens
}

/// The arcs a glyph draws, walking its path data the way a renderer would.
///
/// It understands `M`/`L`/`H`/`V`/`Z` — enough to know where each pen-down
/// starts, which is all the arc's start point needs — and it reads `A`'s seven
/// arguments (rx, ry, rotation, large-arc, sweep, x, y). A curve it cannot
/// place would be a glyph this file cannot vouch for, so an unknown command is
/// a panic rather than a skip.
fn arcs(svg: &str) -> Vec<Arc> {
    let mut arcs = Vec::new();
    for data in path_data(svg) {
        let mut tokens = tokenize(&data).into_iter();
        let mut at = (0f32, 0f32);
        while let Some(token) = tokens.next() {
            let Token::Command(command) = token else {
                panic!("{data:?} opens with a number");
            };
            let relative = command.is_lowercase();
            let number = |tokens: &mut std::vec::IntoIter<Token>| -> f32 {
                let taken = tokens.next();
                match taken {
                    Some(Token::Number(value)) => value,
                    other => panic!("{other:?} where a coordinate belongs"),
                }
            };
            let place = |tokens: &mut std::vec::IntoIter<Token>| -> (f32, f32) {
                let x = number(tokens);
                let y = number(tokens);
                if relative {
                    (at.0 + x, at.1 + y)
                } else {
                    (x, y)
                }
            };
            match command.to_ascii_uppercase() {
                'M' | 'L' => at = place(&mut tokens),
                'H' => {
                    let x = number(&mut tokens);
                    at = (if relative { at.0 + x } else { x }, at.1);
                }
                'V' => {
                    let y = number(&mut tokens);
                    at = (at.0, if relative { at.1 + y } else { y });
                }
                'Z' => {}
                'A' => {
                    let rx = number(&mut tokens);
                    let ry = number(&mut tokens);
                    let _rotation = number(&mut tokens);
                    let large = number(&mut tokens) != 0.;
                    let _sweep = number(&mut tokens);
                    let from = at;
                    at = place(&mut tokens);
                    // every arc here is circular; a glyph with a tilted or oval
                    // one would not be a shape this file can measure
                    assert!(
                        (rx - ry).abs() < f32::EPSILON,
                        "the arc is circular (rx {rx}, ry {ry})",
                    );
                    arcs.push(Arc {
                        from,
                        to: at,
                        radius: rx,
                        large,
                    });
                }
                other => panic!("{other} is not a command these glyphs use"),
            }
        }
    }
    arcs
}

#[gpui_kit::gpui::test]
fn the_family_keeps_one_weight(_cx: &mut gpui::TestAppContext) {
    // Every glyph that shares a row has to share a weight, or the one that is
    // not in the band reads louder than its neighbours whatever its shape.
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

#[gpui_kit::gpui::test]
fn the_attach_is_two_whole_clips(_cx: &mut gpui::TestAppContext) {
    // The glyph that did not read drew two arcs two pixels apart at 16 px, each
    // under two pixels wide — a smudge. The round after that drew one 180° U
    // plus a straight stub, which is readable but is a **half** clip: the wire
    // never comes back, so it reads as a hook rather than as a clip that holds
    // paper. Reported from a screenshot as "attach yarım değil tam olsun".
    //
    // A clip is two whole clips nested: the outer wire and the inner one, each
    // turning over the top and coming back down. The gap between them is what
    // the eye follows, and it has to stay wide enough to survive 16 px.
    let attach = icon_source("icon-paperclip");
    let curves = arcs(&attach);
    assert_eq!(curves.len(), 2, "a clip is an outer wire and an inner one");
    for curve in &curves {
        let share = curve.share_deg();
        assert!(
            (170.0..=190.0).contains(&share),
            "each wire is a whole half turn ({share:.0}°)",
        );
    }
    // The two walls must be far enough apart that a 16 px render keeps them as
    // two edges instead of one fat stroke. The widths are read off the arcs.
    let outer = curves[0].radius;
    let inner = curves[1].radius;
    let gap = outer - inner;
    let drawn_gap = gap * DRAWN_PX / 24.;
    assert!(
        drawn_gap >= 2.,
        "the walls keep air between them ({drawn_gap:.1} px at {DRAWN_PX} px)",
    );
    assert_eq!(path_data(&attach).len(), 2, "the clip is two strokes");
}

#[gpui_kit::gpui::test]
fn the_pencil_is_an_outline(_cx: &mut gpui::TestAppContext) {
    // A pencil drawn as a solid body is a diagonal bar at 16 px: no edge tells
    // the point from the flat end. The outline keeps the barrel's two long
    // sides and the seam against the nib, which is the whole of what a person
    // reads at this size.
    let pencil = icon_source("icon-edit");
    assert!(
        !pencil.contains("fill=\"currentColor\""),
        "the pencil is an outline, not a solid body",
    );
    assert_eq!(
        path_data(&pencil).len(),
        2,
        "the pencil is the body plus the nib seam",
    );
}

#[gpui_kit::gpui::test]
fn the_reprompt_arc_closes_the_circle(_cx: &mut gpui::TestAppContext) {
    // The glyph that did not read drew a sixth of a circle and then a speck of
    // an arrow a few units away from where the arc ended: two marks with no
    // relation, which at 16 px is noise. A re-prompt is a circle, so the arc
    // has to be most of one, with the head at its end.
    let reprompt = icon_source("icon-reprompt");
    let curves = arcs(&reprompt);
    assert_eq!(curves.len(), 1, "the re-prompt is one arc and one head");
    let share = curves[0].share_deg();
    assert!(
        share >= REPROMPT_MIN_SHARE_DEG,
        "the re-prompt's arc is most of a circle ({share:.0}°, want {REPROMPT_MIN_SHARE_DEG:.0}°)",
    );
    assert_eq!(
        path_data(&reprompt).len(),
        2,
        "the re-prompt is one arc and one head",
    );
}
