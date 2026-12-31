use super::*;

/// The transcript's one transient status note. A step part draws it in the
/// typed path and the raw frame draws the same one, so the text is spelled
/// here: two literals would let the drawer and the remover disagree and leave
/// the note in the transcript forever.
pub(crate) const STEP_NOTE: &str = "Working…";

impl Store {
    // ---- notes ----

    pub fn announce(&mut self, text: &str, error: bool, cx: &mut Context<Self>) {
        // land in the focused transcript, else the first tile
        let target = self
            .focused_tile
            .clone()
            .or_else(|| self.open_tiles.first().map(|t| t.key.clone()));
        if let Some(target) = target {
            self.tile_note(&target, text, error, cx);
            return;
        }
        // no tile to land in — a launch-time or folder-level error would
        // otherwise be dropped on the floor with nothing drawn and nothing to
        // read; the window draws this as a banner when it gets a frame
        self.pending_banner = Some((text.to_string(), error));
        self.repaint(cx);
    }

    /// Takes the window-level banner a note became when it had no tile to land
    /// in — `(text, is_error)` — clearing it, so a redraw cannot show the same
    /// message twice.
    pub fn take_banner(&mut self) -> Option<(String, bool)> {
        self.pending_banner.take()
    }

    /// A press on a transcript picture asks the window for the full view. The
    /// tile owns the decoded image and the window owns the overlay, so the
    /// hand-off is the picture's bytes, taken once and cleared like the banner.
    pub fn request_image_preview(
        &mut self,
        name: String,
        png: Arc<Vec<u8>>,
        cx: &mut Context<Self>,
    ) {
        self.pending_image_preview = Some((name, png));
        self.repaint(cx);
    }

    /// Takes that request — `(file name, png)` — clearing it so a redraw cannot
    /// open the same view twice.
    pub fn take_image_preview(&mut self) -> Option<(String, Arc<Vec<u8>>)> {
        self.pending_image_preview.take()
    }

    /// Same note, but only into a tile that actually talks to `ws_key` — a
    /// server's connect/status notes must not surface in a chat that runs on
    /// another server (a draft on one harness must not greet with another
    /// harness's note).
    pub(super) fn announce_for_key(&mut self, ws_key: &str, text: &str, cx: &mut Context<Self>) {
        let matches_key =
            |this: &Self, key: &str| this.tile_net_key_or(key).as_deref() == Some(ws_key);
        let target = self
            .focused_tile
            .clone()
            .filter(|key| matches_key(self, key))
            .or_else(|| {
                self.open_tiles
                    .iter()
                    .map(|t| t.key.clone())
                    .find(|key| matches_key(self, key))
            });
        if let Some(target) = target {
            self.tile_note(&target, text, false, cx);
        }
    }

    pub fn tile_note(&mut self, tile_key: &str, text: &str, error: bool, cx: &mut Context<Self>) {
        let note_key = self.next_key;
        self.next_key += 1;
        if let Some(tile) = self.tile_by_key_mut(tile_key) {
            tile.items.push(Arc::new(ChatItem::SystemNote {
                key: note_key,
                text: text.into(),
                is_error: error,
            }));
        }
        self.repaint(cx);
    }

    /// Drops a note the typed stream added for a transient step. The step
    /// note is status, not history: it must not stay behind after the step.
    pub fn tile_note_remove(&mut self, tile_key: &str, text: &str, cx: &mut Context<Self>) {
        if let Some(tile) = self.tile_by_key_mut(tile_key) {
            tile.items.retain(|item| {
                !matches!(item.as_ref(), ChatItem::SystemNote { text: note, .. } if note == text)
            });
        }
        self.repaint(cx);
    }

    /// Draws a transient note at most once. Two paths can see the same step:
    /// the typed handler draws it from `PartPayload::StepStart` and then
    /// forwards the step frame as raw JSON, and a raw-only adapter has no typed
    /// payload at all. Asking the tile absorbs the duplicate instead of
    /// stacking a second note.
    pub fn tile_note_once(&mut self, tile_key: &str, text: &str, cx: &mut Context<Self>) {
        let draw = match self.tile_by_key(tile_key) {
            Some(tile) => !tile.items.iter().any(|item| {
                matches!(item.as_ref(), ChatItem::SystemNote { text: note, .. } if note == text)
            }),
            // no open tile to draw in: a repaint would be the only effect
            None => false,
        };
        if draw {
            self.tile_note(tile_key, text, false, cx);
        }
    }

    /// Create or evolve the workspace's single "connection lost" note. A drop
    /// within oc::RECONNECT_RESET_AFTER of the previous event rewrites that
    /// note in place (its attempt count climbs); an older drop starts a new
    /// one, so a stable stretch closes the series.
    pub(super) fn reconnect_note(
        &mut self,
        ws_key: &str,
        text: &str,
        error: bool,
        cx: &mut Context<Self>,
    ) {
        let now = Instant::now();
        let expired = match self.reconnect_notes.get(ws_key) {
            Some((_, _, last)) => now.duration_since(*last) >= oc::RECONNECT_RESET_AFTER,
            None => true,
        };
        if expired {
            let Some(tile_key) = self
                .focused_tile
                .clone()
                .or_else(|| self.open_tiles.first().map(|t| t.key.clone()))
            else {
                return;
            };
            let note_key = self.next_key;
            self.next_key += 1;
            if let Some(tile) = self.tile_by_key_mut(&tile_key) {
                tile.items.push(Arc::new(ChatItem::SystemNote {
                    key: note_key,
                    text: text.into(),
                    is_error: error,
                }));
            }
            self.reconnect_notes
                .insert(ws_key.to_string(), (tile_key.clone(), note_key, now));
            self.touch_tile(&tile_key, cx);
        } else {
            let Some((tile_key, note_key, last)) = self.reconnect_notes.get_mut(ws_key) else {
                return;
            };
            *last = now;
            let (tile_key, note_key) = (tile_key.clone(), *note_key);
            self.rewrite_note(&tile_key, note_key, text, error);
            self.touch_tile(&tile_key, cx);
        }
    }

    /// Flip the workspace's live reconnect note to its settled "reconnected"
    /// text. Only a series with a prior "connection lost" answers: the pump
    /// reports Connected on every attach, including the quiet first one.
    pub(super) fn settle_reconnect_note(&mut self, ws_key: &str, cx: &mut Context<Self>) {
        let Some((tile_key, note_key)) = self
            .reconnect_notes
            .get(ws_key)
            .map(|(t, n, _)| (t.clone(), *n))
        else {
            return;
        };
        self.reconnect_notes.get_mut(ws_key).unwrap().2 = Instant::now();
        self.rewrite_note(&tile_key, note_key, "Event stream reconnected.", false);
        self.touch_tile(&tile_key, cx);
    }

    /// Rewrite one SystemNote's text/severity inside its tile's item list.
    fn rewrite_note(&mut self, tile_key: &str, note_key: usize, text: &str, error: bool) {
        if let Some(tile) = self.tile_by_key_mut(tile_key) {
            for item in &mut tile.items {
                if matches!(item.as_ref(), ChatItem::SystemNote { key, .. } if *key == note_key) {
                    if let ChatItem::SystemNote {
                        text: t,
                        is_error: e,
                        ..
                    } = Arc::make_mut(item)
                    {
                        *t = text.into();
                        *e = error;
                    }
                    break;
                }
            }
        }
    }

    pub(super) fn post_note_for_session(&mut self, session_id: &str, text: &str, error: bool) {
        let note_key = self.next_key;
        self.next_key += 1;
        if let Some(tile_key) = self.tile_by_session.get(session_id).cloned()
            && let Some(tile) = self.tile_by_key_mut(&tile_key)
        {
            tile.items.push(Arc::new(ChatItem::SystemNote {
                key: note_key,
                text: text.into(),
                is_error: error,
            }));
            return;
        }
        let title = self.title_for(session_id);
        let target = self
            .focused_tile
            .clone()
            .or_else(|| self.open_tiles.first().map(|t| t.key.clone()));
        if let Some(target) = target
            && let Some(tile) = self.tile_by_key_mut(&target)
        {
            tile.items.push(Arc::new(ChatItem::SystemNote {
                key: note_key,
                text: format!("{title}: {text}"),
                is_error: error,
            }));
        }
    }
}
