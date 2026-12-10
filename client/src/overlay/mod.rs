//! Ghost overlay (Agent A, A67): name tags with distance over other players, arrows at the screen
//! edge for players off screen or behind the camera, and a one-line HUD.
//!
//! **v0 draws in its own window** (`win`, Windows only): click-through and see-through, owned by
//! larp's window so it stays just above it (and stays out of `Process.MainWindowHandle`, which the
//! runner uses). larp only runs windowed or borderless (its "fullscreen" is borderless,
//! `larp-gpu` host.rs), so such a window always shows over the game, and the runner's screenshots,
//! copied from the screen while larp is in front, include it. A Present hook (B lane) can replace
//! the window later; this layout stays.
//!
//! This file is the layout: plain math on [`Frame`], tested on any OS.

#[cfg(windows)]
pub mod chat;
#[cfg(windows)]
pub mod win;

/// The chat lives in a Windows-only module (GDI window + low-level keyboard hook). Other targets
/// keep the same tiny API as no-ops so `core/session.rs` and `core/entry.rs` compile unchanged for
/// the Linux server build (`cargo build --workspace` in `bin/dropin`).
#[cfg(not(windows))]
pub mod chat {
    pub fn start(_name: &str, _chat_on: bool, _log: impl Fn(String) + Send + 'static) {}
    pub fn push_line(_text: &str) {}
    pub fn drain_outgoing() -> Vec<String> {
        Vec::new()
    }
    /// B125 stubs: no window off Windows, so the account flow just stays quiet.
    pub fn open_login(_text: &str) {}
    pub fn login_result(_ok: bool, _text: &str) {}
    pub fn drain_login() -> Vec<(String, String, bool)> {
        Vec::new()
    }
}

use crate::core::session::GhostView;

/// What the tick hands the overlay each frame.
#[derive(Clone, Debug, Default)]
pub struct Frame {
    /// False outside the world (loading, menus, cutscenes): draw nothing but the HUD.
    pub in_world: bool,
    pub hud: String,
    pub ghosts: Vec<GhostView>,
}

/// A rectangle in window client pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// The title draws 16:9 and larp letterboxes any other window shape: the picture's rectangle in a
/// client area of `w` × `h`.
pub fn picture(w: f32, h: f32) -> Rect {
    const ASPECT: f32 = 16.0 / 9.0;
    if w <= 0.0 || h <= 0.0 {
        return Rect {
            x: 0.0,
            y: 0.0,
            w: 0.0,
            h: 0.0,
        };
    }
    if w / h > ASPECT {
        let pw = h * ASPECT;
        Rect {
            x: (w - pw) / 2.0,
            y: 0.0,
            w: pw,
            h,
        }
    } else {
        let ph = w / ASPECT;
        Rect {
            x: 0.0,
            y: (h - ph) / 2.0,
            w,
            h: ph,
        }
    }
}

/// Which edge an off-screen marker sits on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    Left,
    Right,
    Top,
    /// Behind the camera.
    Bottom,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    /// A name tag centred on (x, y) in client pixels: `name` over `dist`.
    Tag {
        x: f32,
        y: f32,
        name: String,
        dist: String,
        faded: bool,
    },
    /// A marker at the picture's edge for someone off screen.
    Arrow {
        x: f32,
        y: f32,
        edge: Edge,
        label: String,
    },
}

/// Tags further than this are hidden (too small to matter); arrows still show.
pub const MAX_TAG_DIST: f64 = 500.0;
/// Margin between edge markers and the picture's border, pixels.
pub const EDGE_MARGIN: f32 = 28.0;

fn dist_text(d: f64) -> String {
    if !d.is_finite() {
        String::new()
    } else if d < 1000.0 {
        format!("{d:.0} m")
    } else {
        format!("{:.1} km", d / 1000.0)
    }
}

/// The items to draw for `frame` in a client area of `w` × `h`.
pub fn layout(frame: &Frame, w: f32, h: f32) -> Vec<Item> {
    let mut items = Vec::new();
    if !frame.in_world {
        return items;
    }
    let pic = picture(w, h);
    if pic.w < 50.0 {
        return items;
    }
    let to_px = |p: [f32; 2]| (pic.x + p[0] * pic.w, pic.y + p[1] * pic.h);
    let clamp_x = |x: f32| x.clamp(pic.x + EDGE_MARGIN, pic.x + pic.w - EDGE_MARGIN);
    let clamp_y = |y: f32| y.clamp(pic.y + EDGE_MARGIN, pic.y + pic.h - EDGE_MARGIN);
    for g in &frame.ghosts {
        let dist = dist_text(g.dist);
        let label = format!("{} {dist}", g.name).trim().to_string();
        let faded = !matches!(
            g.kind,
            revived_net::SampleKind::Interpolated | revived_net::SampleKind::Extrapolated
        );
        match g.tag.or(g.screen) {
            Some(p) if (0.0..=1.0).contains(&p[0]) && (0.0..=1.0).contains(&p[1]) => {
                if g.dist <= MAX_TAG_DIST || !g.dist.is_finite() {
                    let (x, y) = to_px(p);
                    items.push(Item::Tag {
                        x,
                        y,
                        name: g.name.clone(),
                        dist,
                        faded,
                    });
                }
            }
            Some(p) => {
                // In front but off the picture: on the nearest edge, along the line from the centre.
                let (cx, cy) = (p[0] - 0.5, p[1] - 0.5);
                let edge = if cx.abs() * pic.w >= cy.abs() * pic.h {
                    if cx < 0.0 {
                        Edge::Left
                    } else {
                        Edge::Right
                    }
                } else if cy < 0.0 {
                    Edge::Top
                } else {
                    Edge::Bottom
                };
                let s = 0.5 / cx.abs().max(cy.abs()).max(1e-6);
                let (x, y) = to_px([0.5 + cx * s, 0.5 + cy * s]);
                items.push(Item::Arrow {
                    x: clamp_x(x),
                    y: clamp_y(y),
                    edge,
                    label,
                });
            }
            None => {
                // Behind the camera: along the bottom, on the side they're on.
                let x = pic.x + g.side * pic.w;
                items.push(Item::Arrow {
                    x: clamp_x(x),
                    y: pic.y + pic.h - EDGE_MARGIN,
                    edge: Edge::Bottom,
                    label,
                });
            }
        }
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;
    use revived_net::proto::PlayerState;
    use revived_net::SampleKind;

    fn ghost(name: &str, tag: Option<[f32; 2]>, side: f32, dist: f64) -> GhostView {
        GhostView {
            id: 1,
            name: name.into(),
            state: PlayerState::default(),
            kind: SampleKind::Interpolated,
            dist,
            screen: tag,
            tag,
            side,
        }
    }

    #[test]
    fn letterbox() {
        assert_eq!(
            picture(1920.0, 1080.0),
            Rect {
                x: 0.0,
                y: 0.0,
                w: 1920.0,
                h: 1080.0
            }
        );
        let wide = picture(2560.0, 1080.0);
        assert_eq!((wide.x, wide.w), (320.0, 1920.0));
        let tall = picture(1920.0, 1200.0);
        assert_eq!((tall.y, tall.h), (60.0, 1080.0));
    }

    #[test]
    fn tags_arrows_and_behind() {
        let frame = Frame {
            in_world: true,
            hud: String::new(),
            ghosts: vec![
                ghost("on", Some([0.8, 0.54]), 0.8, 9.3),
                ghost("left", Some([-0.5, 0.5]), 0.0, 17.0),
                ghost("behind", None, 0.9, 4.0),
                ghost("far", Some([0.5, 0.5]), 0.5, 2500.0),
            ],
        };
        let items = layout(&frame, 1920.0, 1080.0);
        assert_eq!(items.len(), 3, "{items:?}");
        assert!(
            matches!(&items[0], Item::Tag { x, y, name, dist, .. } if (*x - 1536.0).abs() < 0.5 && (*y - 583.2).abs() < 0.5 && name == "on" && dist == "9 m")
        );
        assert!(
            matches!(&items[1], Item::Arrow { x, edge: Edge::Left, label, .. } if *x == EDGE_MARGIN && label == "left 17 m")
        );
        assert!(
            matches!(&items[2], Item::Arrow { x, y, edge: Edge::Bottom, .. } if (*x - 1728.0).abs() < 0.5 && *y == 1080.0 - EDGE_MARGIN)
        );
    }

    #[test]
    fn nothing_outside_the_world() {
        let frame = Frame {
            in_world: false,
            hud: "x".into(),
            ghosts: vec![ghost("a", Some([0.5, 0.5]), 0.5, 1.0)],
        };
        assert!(layout(&frame, 1920.0, 1080.0).is_empty());
        assert_eq!(dist_text(1234.0), "1.2 km");
    }
}
