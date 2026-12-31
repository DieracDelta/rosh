//! Bounded Kitty graphics protocol state tracked per screen in a [`Framebuffer`].
//!
//! Captures APC sequences (`ESC _ G ... ESC \`) so Kitty graphics images
//! (such as Ghostty inline diagrams) survive rosh state diffs, roaming, and
//! reconnects, and are cleanly deleted when removed or on exit.

use std::collections::VecDeque;
use std::sync::Arc;

/// Delete-all Kitty graphics sequence (silent).
pub const DELETE_ALL_SEQ: &str = "\x1b_Ga=d,d=A,q=2\x1b\\";

/// Maximum size of one Kitty APC payload (8 MiB).
pub const MAX_PAYLOAD_BYTES: usize = 8 * 1024 * 1024;
/// Maximum number of retained Kitty images per screen.
const MAX_IMAGES: usize = 32;
/// Maximum combined payload bytes across all retained Kitty images on one screen.
const MAX_TOTAL_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KittyImage {
    pub key: u64,
    pub explicit_id: Option<u32>,
    pub row: usize,
    pub col: usize,
    pub revision: u64,
    bytes: usize,
    /// Intrinsic or cropped pixel dimensions (for cursor advancement).
    width_px: Option<u32>,
    height_px: Option<u32>,
    display_rows: Option<u32>,
    display_cols: Option<u32>,
    advance_cursor: bool,
    /// Raw APC payloads (starting with `'G'`, without `ESC _` or `ESC \`):
    /// the transmission (`data_chunks` of them), then any `a=p` placements.
    pub chunks: Vec<Arc<str>>,
    /// How many leading `chunks` carry the image data.
    data_chunks: usize,
    /// Identity of the transmitted data: unchanged while only its
    /// placements change, so the client keeps the data it already has.
    pub data_id: u64,
    /// Shown on screen. Lowercase deletes (`a=d,d=a`, `a=d,d=i`) remove the
    /// placements but keep the data, which a later `a=p,i=N` shows again.
    pub placed: bool,
    /// Its animation's frames (`a=f`, with their continuation chunks) and
    /// compositions (`a=c`), in order. Only ever appended to: a client is sent
    /// the ones it has not had, since a frame sent twice is two frames.
    pub frames: Vec<Arc<str>>,
    /// Its playback commands (`a=a`), the latest of each kind
    /// (`animation_control_kind`).
    pub controls: Vec<Arc<str>>,
}

/// Most animation frames and compositions kept per image.
const MAX_FRAME_CHUNKS: usize = 4096;

/// What a playback command (`a=a`) sets, to keep only the latest of each kind:
/// its keys other than the action, image and quiet ones, and the frame `r` it is
/// about (a frame's gap is per frame). A client stepping an animation itself
/// (`a=a,c=N` every tick) then keeps one command, not one per tick.
fn animation_control_kind(payload: &str) -> String {
    let body = payload.strip_prefix('G').unwrap_or(payload);
    let header = body.split(';').next().unwrap_or(body);
    let mut keys: Vec<&str> = Vec::new();
    let mut frame = "";
    for pair in header.split(',') {
        let (key, val) = pair.split_once('=').unwrap_or((pair, ""));
        match key {
            "a" | "i" | "I" | "q" | "p" => {}
            "r" => {
                frame = val;
                keys.push(key);
            }
            _ => keys.push(key),
        }
    }
    keys.sort_unstable();
    format!("{}/{frame}", keys.join(","))
}

impl KittyImage {
    /// The chunks that carry its data (before the placements).
    #[must_use]
    pub fn data_chunks(&self) -> &[Arc<str>] {
        &self.chunks[..self.data_chunks.min(self.chunks.len())]
    }

    /// The chunks that only place it (after the data).
    #[must_use]
    pub fn placement_chunks(&self) -> &[Arc<str>] {
        &self.chunks[self.data_chunks.min(self.chunks.len())..]
    }

    /// Whether the data's own first chunk also places it (`a=T`).
    #[must_use]
    pub fn data_places(&self) -> bool {
        self.chunks
            .first()
            .and_then(|chunk| parse_control(chunk))
            .is_some_and(|ctrl| ctrl.action == Some("T"))
    }

    /// Take it off the screen, keeping the data: the placements go, and an
    /// `a=T` transmission becomes `a=t` (transmit only), so replaying the
    /// data on its own shows nothing.
    fn unplace(&mut self) -> usize {
        if !self.placed {
            return 0;
        }
        self.placed = false;
        let before = self.bytes;
        let dropped: usize = self.placement_chunks().iter().map(|c| c.len()).sum();
        self.chunks.truncate(self.data_chunks);
        if let Some(first) = self.chunks.first_mut() {
            let (header, rest) = first
                .split_once(';')
                .map_or((&**first, None), |(h, r)| (h, Some(r)));
            if header.split(',').any(|kv| kv == "a=T" || kv == "Ga=T") {
                let header: Vec<&str> = header
                    .split(',')
                    .map(|kv| match kv {
                        "a=T" => "a=t",
                        "Ga=T" => "Ga=t",
                        other => other,
                    })
                    .collect();
                let mut rewritten = header.join(",");
                if let Some(rest) = rest {
                    rewritten.push(';');
                    rewritten.push_str(rest);
                }
                *first = Arc::from(rewritten);
            }
        }
        self.bytes = self.bytes.saturating_sub(dropped);
        before - self.bytes
    }
}

#[derive(Debug, Clone, Default)]
pub struct KittyGraphicsState {
    images: VecDeque<KittyImage>,
    total_bytes: usize,
    in_progress: Option<KittyImage>,
    next_anon_key: u64,
    next_revision: u64,
    next_data_id: u64,
    /// A frame (`a=f`) arriving in chunks: its image's key, chunks, bytes.
    frame_in_progress: Option<(u64, Vec<Arc<str>>, usize)>,
}

impl PartialEq for KittyGraphicsState {
    fn eq(&self, other: &Self) -> bool {
        self.images.len() == other.images.len()
            && self.images.iter().zip(&other.images).all(|(a, b)| {
                a.key == b.key
                    && a.placed == b.placed
                    && a.frames.len() == b.frames.len()
                    && a.controls == b.controls
                    && a.row == b.row
                    && a.col == b.col
                    && a.chunks.len() == b.chunks.len()
                    && a.chunks
                        .iter()
                        .zip(&b.chunks)
                        .all(|(x, y)| Arc::ptr_eq(x, y) || x == y)
            })
    }
}

impl Eq for KittyGraphicsState {}

#[derive(Debug, Default)]
struct Control<'a> {
    action: Option<&'a str>,
    delete: Option<&'a str>,
    medium: Option<&'a str>,
    format: Option<u32>,
    image_id: Option<u32>,
    image_number: Option<u32>,
    width_px: Option<u32>,
    height_px: Option<u32>,
    crop_w: Option<u32>,
    crop_h: Option<u32>,
    display_cols: Option<u32>,
    display_rows: Option<u32>,
    no_cursor_move: bool,
    more: bool,
    has_more_key: bool,
}

fn parse_control(payload: &str) -> Option<Control<'_>> {
    let body = payload.strip_prefix('G')?;
    let header = body.split(';').next().unwrap_or(body);
    let mut ctrl = Control::default();
    for pair in header.split(',') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        match k {
            "a" => ctrl.action = Some(v),
            "d" => ctrl.delete = Some(v),
            "t" => ctrl.medium = Some(v),
            "f" => ctrl.format = v.parse::<u32>().ok(),
            "i" => ctrl.image_id = v.parse::<u32>().ok(),
            "I" => ctrl.image_number = v.parse::<u32>().ok(),
            "s" => ctrl.width_px = v.parse::<u32>().ok().filter(|&n| n > 0),
            "v" => ctrl.height_px = v.parse::<u32>().ok().filter(|&n| n > 0),
            "w" => ctrl.crop_w = v.parse::<u32>().ok().filter(|&n| n > 0),
            "h" => ctrl.crop_h = v.parse::<u32>().ok().filter(|&n| n > 0),
            "c" => ctrl.display_cols = v.parse::<u32>().ok().filter(|&n| n > 0),
            "r" => ctrl.display_rows = v.parse::<u32>().ok().filter(|&n| n > 0),
            "C" => ctrl.no_cursor_move = v == "1",
            "m" => {
                ctrl.has_more_key = true;
                ctrl.more = v == "1";
            }
            _ => {}
        }
    }
    Some(ctrl)
}

/// Extract `(width, height)` from a base64-encoded PNG `IHDR` header when
/// `f=100` is sent without explicit `s=`/`v=` keys.
fn png_dimensions(payload: &str) -> Option<(u32, u32)> {
    let (_, data) = payload.split_once(';')?;
    let prefix = data.get(..32)?;
    let bytes = crate::crypto::base64_decode(prefix)?;
    if bytes.len() < 24 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    (w > 0 && h > 0).then_some((w, h))
}

/// Compute `(rows, cols)` occupied by a placed image, per Kitty graphics rules.
fn placement_cells(
    width_px: Option<u32>,
    height_px: Option<u32>,
    display_rows: Option<u32>,
    display_cols: Option<u32>,
    cell_px: Option<(u32, u32)>,
) -> Option<(usize, usize)> {
    let (rows, cols) = match (display_rows, display_cols) {
        (Some(r), Some(c)) => (r, c),
        (Some(r), None) => {
            let c = match (width_px, height_px, cell_px) {
                (Some(w), Some(h), Some((cw, ch))) => {
                    let num = u64::from(r) * u64::from(ch) * u64::from(w);
                    let den = u64::from(h) * u64::from(cw);
                    u32::try_from(num.div_ceil(den)).unwrap_or(u32::MAX)
                }
                _ => 0,
            };
            (r, c)
        }
        (None, Some(c)) => {
            let r = match (width_px, height_px, cell_px) {
                (Some(w), Some(h), Some((cw, ch))) => {
                    let num = u64::from(c) * u64::from(cw) * u64::from(h);
                    let den = u64::from(w) * u64::from(ch);
                    u32::try_from(num.div_ceil(den)).unwrap_or(u32::MAX)
                }
                _ => 0,
            };
            (r, c)
        }
        (None, None) => {
            let (cw, ch) = cell_px?;
            let r = height_px.map_or(0, |h| h.div_ceil(ch));
            let c = width_px.map_or(0, |w| w.div_ceil(cw));
            (r, c)
        }
    };
    if rows == 0 && cols == 0 {
        None
    } else {
        Some((rows as usize, cols as usize))
    }
}

/// If `payload` is a Kitty graphics capability query (`a=q`), return the
/// reply sequence to send back to the remote application. Only direct
/// (`t=d`, the default) transmission works over rosh; file and shared-memory
/// probes (`t=f`, `t=t`, `t=s`) are refused so tools like `kitten icat`
/// automatically choose stream mode.
#[must_use]
pub fn query_reply(payload: &str) -> Option<String> {
    let ctrl = parse_control(payload)?;
    if ctrl.action != Some("q") {
        return None;
    }
    let mut out = String::from("\x1b_G");
    let mut sep = false;
    if let Some(id) = ctrl.image_id {
        use std::fmt::Write as _;
        let _ = write!(out, "i={id}");
        sep = true;
    }
    if let Some(num) = ctrl.image_number {
        use std::fmt::Write as _;
        if sep {
            out.push(',');
        }
        let _ = write!(out, "I={num}");
    }
    if matches!(ctrl.medium, None | Some("d")) {
        out.push_str(";OK\x1b\\");
    } else {
        out.push_str(";ENOTSUP:direct transmission only\x1b\\");
    }
    Some(out)
}

impl KittyGraphicsState {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.images.is_empty()
    }

    #[must_use]
    pub fn images(&self) -> &VecDeque<KittyImage> {
        &self.images
    }

    pub fn clear(&mut self) {
        self.images.clear();
        self.total_bytes = 0;
        self.in_progress = None;
        self.frame_in_progress = None;
    }

    /// Remove images whose anchor row falls within `start..=end`.
    pub fn clear_rows(&mut self, start: usize, end: usize) {
        if self
            .in_progress
            .as_ref()
            .is_some_and(|p| p.row >= start && p.row <= end)
        {
            self.in_progress = None;
        }
        let mut removed_bytes = 0usize;
        self.images.retain(|img| {
            if img.placed && img.row >= start && img.row <= end {
                removed_bytes += img.bytes;
                false
            } else {
                true
            }
        });
        self.total_bytes = self.total_bytes.saturating_sub(removed_bytes);
    }

    /// Shift images up by `n` rows within `top..=bottom` (scrolling up / DL),
    /// evicting any that scroll past `top`.
    pub fn delete_lines(&mut self, top: usize, bottom: usize, n: usize) {
        if n == 0 {
            return;
        }
        if let Some(p) = &mut self.in_progress
            && p.row >= top
            && p.row <= bottom
        {
            if p.row < top + n {
                self.in_progress = None;
            } else {
                p.row -= n;
            }
        }
        let mut removed_bytes = 0usize;
        self.images.retain_mut(|img| {
            if !img.placed || img.row < top || img.row > bottom {
                return true;
            }
            if img.row < top + n {
                removed_bytes += img.bytes;
                false
            } else {
                img.row -= n;
                true
            }
        });
        self.total_bytes = self.total_bytes.saturating_sub(removed_bytes);
    }

    /// Shift images down by `n` rows within `top..=bottom` (scrolling down / IL),
    /// evicting any that scroll past `bottom`.
    pub fn insert_lines(&mut self, top: usize, bottom: usize, n: usize) {
        if n == 0 {
            return;
        }
        if let Some(p) = &mut self.in_progress
            && p.row >= top
            && p.row <= bottom
        {
            if p.row + n > bottom {
                self.in_progress = None;
            } else {
                p.row += n;
            }
        }
        let mut removed_bytes = 0usize;
        self.images.retain_mut(|img| {
            if !img.placed || img.row < top || img.row > bottom {
                return true;
            }
            if img.row + n > bottom {
                removed_bytes += img.bytes;
                false
            } else {
                img.row += n;
                true
            }
        });
        self.total_bytes = self.total_bytes.saturating_sub(removed_bytes);
    }

    /// Apply a Kitty graphics APC payload at `(row, col)`. Returns
    /// `Some((rows, cols))` when the command placed an image without `C=1`
    /// and the terminal should advance the cursor across the placement.
    pub fn apply(
        &mut self,
        row: usize,
        col: usize,
        cell_px: Option<(u32, u32)>,
        payload: &str,
    ) -> Option<(usize, usize)> {
        if payload.len() > MAX_PAYLOAD_BYTES {
            self.in_progress = None;
            return None;
        }
        let ctrl = parse_control(payload)?;
        if ctrl.action == Some("q") {
            return None;
        }
        if ctrl.action == Some("d") {
            match ctrl.delete {
                Some("A") => self.clear(),
                // Placements only (the protocol's default): the data stays
                // for a later `a=p` (pi-tui's redraws send `d=a`, then
                // `a=p` for each image it already uploaded).
                None | Some("a") => self.unplace_where(|_| true),
                Some("i") => {
                    if let Some(id) = ctrl.image_id {
                        self.unplace_where(|img| img.key == u64::from(id));
                    }
                }
                Some("I" | "p" | "P") => {
                    if let Some(id) = ctrl.image_id {
                        self.remove_by_key(u64::from(id));
                    }
                }
                _ => {}
            }
            return None;
        }

        // Continuation chunk (`m=1` or `m=0` with no `a=` and no `i=`): of a
        // frame being sent, else of an upload.
        if ctrl.has_more_key && ctrl.action.is_none() && ctrl.image_id.is_none() {
            if let Some((key, mut chunks, bytes)) = self.frame_in_progress.take() {
                chunks.push(Arc::from(payload));
                let bytes = bytes.saturating_add(payload.len());
                if ctrl.more {
                    self.frame_in_progress = Some((key, chunks, bytes));
                } else {
                    self.add_frames(key, chunks, bytes);
                }
                return None;
            }
            if let Some(mut pending) = self.in_progress.take() {
                if pending.bytes.saturating_add(payload.len()) > MAX_TOTAL_BYTES {
                    return None;
                }
                pending.bytes = pending.bytes.saturating_add(payload.len());
                pending.chunks.push(Arc::from(payload));
                if ctrl.more {
                    self.in_progress = Some(pending);
                } else {
                    let advance = pending.advance_cursor.then(|| {
                        placement_cells(
                            pending.width_px,
                            pending.height_px,
                            pending.display_rows,
                            pending.display_cols,
                            cell_px,
                        )
                    });
                    self.insert_completed(pending);
                    return advance.flatten();
                }
            }
            return None;
        }

        // Placement of an already-uploaded image (`a=p` with `i=N`).
        if ctrl.action == Some("p") {
            if let Some(id) = ctrl.image_id {
                let key = u64::from(id);
                if let Some(existing) = self.images.iter_mut().find(|img| img.key == key)
                    && self.total_bytes.saturating_add(payload.len()) <= MAX_TOTAL_BYTES
                {
                    self.next_revision = self.next_revision.wrapping_add(1);
                    existing.placed = true;
                    existing.row = row;
                    existing.col = col;
                    existing.revision = self.next_revision;
                    existing.bytes = existing.bytes.saturating_add(payload.len());
                    self.total_bytes = self.total_bytes.saturating_add(payload.len());
                    existing.chunks.push(Arc::from(payload));
                    if !ctrl.no_cursor_move {
                        return placement_cells(
                            ctrl.crop_w.or(existing.width_px),
                            ctrl.crop_h.or(existing.height_px),
                            ctrl.display_rows,
                            ctrl.display_cols,
                            cell_px,
                        );
                    }
                }
            }
            return None;
        }

        // Animation (`a=f` frames, `a=c` compositions, `a=a` playback) of an
        // image already here: kept with it, so a redraw or a new client gets the
        // whole animation. Of an image not here: nothing to keep.
        if matches!(ctrl.action, Some("f" | "a" | "c")) {
            let key = ctrl.image_id.map(u64::from)?;
            if !self.images.iter().any(|img| img.key == key) {
                return None;
            }
            match ctrl.action {
                Some("f") if ctrl.more => {
                    self.frame_in_progress = Some((key, vec![Arc::from(payload)], payload.len()));
                }
                Some("a") => self.set_control(key, payload),
                _ => self.add_frames(key, vec![Arc::from(payload)], payload.len()),
            }
            return None;
        }

        // Start of a new transmission/placement (`a=T`, `a=t`, or default).
        let png_dims =
            if ctrl.format == Some(100) && (ctrl.width_px.is_none() || ctrl.height_px.is_none()) {
                png_dimensions(payload)
            } else {
                None
            };
        let width_px = ctrl
            .crop_w
            .or(ctrl.width_px)
            .or_else(|| png_dims.map(|(w, _)| w));
        let height_px = ctrl
            .crop_h
            .or(ctrl.height_px)
            .or_else(|| png_dims.map(|(_, h)| h));
        let advance_cursor = ctrl.action == Some("T") && !ctrl.no_cursor_move;

        let key = match ctrl.image_id {
            Some(id) => u64::from(id),
            None => {
                self.next_anon_key = self.next_anon_key.wrapping_add(1);
                (1u64 << 32) | self.next_anon_key
            }
        };
        self.next_revision = self.next_revision.wrapping_add(1);
        let entry = KittyImage {
            key,
            explicit_id: ctrl.image_id,
            row,
            col,
            revision: self.next_revision,
            bytes: payload.len(),
            width_px,
            height_px,
            display_rows: ctrl.display_rows,
            display_cols: ctrl.display_cols,
            advance_cursor,
            chunks: vec![Arc::from(payload)],
            data_chunks: 1,
            data_id: 0,
            // `a=t` (and the default action) only transmits.
            placed: ctrl.action == Some("T"),
            frames: Vec::new(),
            controls: Vec::new(),
        };
        if ctrl.more {
            self.in_progress = Some(entry);
            None
        } else {
            self.in_progress = None;
            let advance = advance_cursor.then(|| {
                placement_cells(
                    width_px,
                    height_px,
                    ctrl.display_rows,
                    ctrl.display_cols,
                    cell_px,
                )
            });
            self.insert_completed(entry);
            advance.flatten()
        }
    }

    /// Append one frame or composition (`chunks`, `bytes` long) to image
    /// `key`'s animation; past the budgets it is not kept.
    fn add_frames(&mut self, key: u64, chunks: Vec<Arc<str>>, bytes: usize) {
        if self.total_bytes.saturating_add(bytes) > MAX_TOTAL_BYTES {
            return;
        }
        let Some(img) = self.images.iter_mut().find(|img| img.key == key) else {
            return;
        };
        if img.frames.len() + chunks.len() > MAX_FRAME_CHUNKS {
            return;
        }
        img.frames.extend(chunks);
        img.bytes = img.bytes.saturating_add(bytes);
        self.total_bytes = self.total_bytes.saturating_add(bytes);
    }

    /// A playback command for image `key`: it replaces the last of its kind.
    fn set_control(&mut self, key: u64, payload: &str) {
        let Some(img) = self.images.iter_mut().find(|img| img.key == key) else {
            return;
        };
        let kind = animation_control_kind(payload);
        let mut freed = 0usize;
        img.controls.retain(|c| {
            let same = animation_control_kind(c) == kind;
            if same {
                freed += c.len();
            }
            !same
        });
        img.bytes = img.bytes.saturating_sub(freed);
        self.total_bytes = self.total_bytes.saturating_sub(freed);
        if self.total_bytes.saturating_add(payload.len()) > MAX_TOTAL_BYTES {
            return;
        }
        img.controls.push(Arc::from(payload));
        img.bytes = img.bytes.saturating_add(payload.len());
        self.total_bytes = self.total_bytes.saturating_add(payload.len());
    }

    fn remove_by_key(&mut self, key: u64) {
        if self.in_progress.as_ref().is_some_and(|p| p.key == key) {
            self.in_progress = None;
        }
        if self
            .frame_in_progress
            .as_ref()
            .is_some_and(|(k, _, _)| *k == key)
        {
            self.frame_in_progress = None;
        }
        if let Some(pos) = self.images.iter().position(|img| img.key == key)
            && let Some(removed) = self.images.remove(pos)
        {
            self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
        }
    }

    /// Delete the placements of the images `which` selects, keeping their data.
    fn unplace_where(&mut self, which: impl Fn(&KittyImage) -> bool) {
        let mut freed = 0usize;
        for img in self.images.iter_mut().filter(|img| which(img)) {
            freed += img.unplace();
        }
        self.total_bytes = self.total_bytes.saturating_sub(freed);
    }

    fn insert_completed(&mut self, mut entry: KittyImage) {
        entry.data_chunks = entry.chunks.len();
        self.next_data_id = self.next_data_id.wrapping_add(1);
        entry.data_id = self.next_data_id;
        self.remove_by_key(entry.key);
        while self.images.len() >= MAX_IMAGES
            || self.total_bytes.saturating_add(entry.bytes) > MAX_TOTAL_BYTES
        {
            let Some(evicted) = self.images.pop_front() else {
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(evicted.bytes);
        }
        if self.total_bytes.saturating_add(entry.bytes) <= MAX_TOTAL_BYTES {
            self.total_bytes = self.total_bytes.saturating_add(entry.bytes);
            self.images.push_back(entry);
        }
    }
}
