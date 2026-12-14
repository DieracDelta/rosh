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
    /// Raw APC payloads (starting with `'G'`, without `ESC _` or `ESC \`).
    pub chunks: Vec<Arc<str>>,
}

#[derive(Debug, Clone, Default)]
pub struct KittyGraphicsState {
    images: VecDeque<KittyImage>,
    total_bytes: usize,
    in_progress: Option<KittyImage>,
    next_anon_key: u64,
    next_revision: u64,
}

impl PartialEq for KittyGraphicsState {
    fn eq(&self, other: &Self) -> bool {
        self.images.len() == other.images.len()
            && self.images.iter().zip(&other.images).all(|(a, b)| {
                a.key == b.key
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
    image_id: Option<u32>,
    image_number: Option<u32>,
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
            "i" => ctrl.image_id = v.parse::<u32>().ok(),
            "I" => ctrl.image_number = v.parse::<u32>().ok(),
            "m" => {
                ctrl.has_more_key = true;
                ctrl.more = v == "1";
            }
            _ => {}
        }
    }
    Some(ctrl)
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
            if img.row >= start && img.row <= end {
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
            if img.row < top || img.row > bottom {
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
            if img.row < top || img.row > bottom {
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

    pub fn apply(&mut self, row: usize, col: usize, payload: &str) {
        if payload.len() > MAX_PAYLOAD_BYTES {
            self.in_progress = None;
            return;
        }
        let Some(ctrl) = parse_control(payload) else {
            return;
        };
        if ctrl.action == Some("q") {
            return;
        }
        if ctrl.action == Some("d") {
            match ctrl.delete {
                None | Some("a" | "A") => self.clear(),
                Some("i" | "I" | "p" | "P") => {
                    if let Some(id) = ctrl.image_id {
                        self.remove_by_key(u64::from(id));
                    }
                }
                _ => {}
            }
            return;
        }

        // Continuation chunk (`m=1` or `m=0` with no `a=` and no `i=`).
        if ctrl.has_more_key && ctrl.action.is_none() && ctrl.image_id.is_none() {
            if let Some(mut pending) = self.in_progress.take() {
                if pending.bytes.saturating_add(payload.len()) > MAX_TOTAL_BYTES {
                    return;
                }
                pending.bytes = pending.bytes.saturating_add(payload.len());
                pending.chunks.push(Arc::from(payload));
                if ctrl.more {
                    self.in_progress = Some(pending);
                } else {
                    self.insert_completed(pending);
                }
            }
            return;
        }

        // Placement of an already-uploaded image (`a=p` with `i=N`).
        if ctrl.action == Some("p") {
            if let Some(id) = ctrl.image_id {
                let key = u64::from(id);
                if let Some(existing) = self.images.iter_mut().find(|img| img.key == key)
                    && self.total_bytes.saturating_add(payload.len()) <= MAX_TOTAL_BYTES
                {
                    self.next_revision = self.next_revision.wrapping_add(1);
                    existing.row = row;
                    existing.col = col;
                    existing.revision = self.next_revision;
                    existing.bytes = existing.bytes.saturating_add(payload.len());
                    self.total_bytes = self.total_bytes.saturating_add(payload.len());
                    existing.chunks.push(Arc::from(payload));
                }
            }
            return;
        }

        // Start of a new transmission/placement (`a=T`, `a=t`, or default).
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
            chunks: vec![Arc::from(payload)],
        };
        if ctrl.more {
            self.in_progress = Some(entry);
        } else {
            self.in_progress = None;
            self.insert_completed(entry);
        }
    }

    fn remove_by_key(&mut self, key: u64) {
        if self.in_progress.as_ref().is_some_and(|p| p.key == key) {
            self.in_progress = None;
        }
        if let Some(pos) = self.images.iter().position(|img| img.key == key)
            && let Some(removed) = self.images.remove(pos)
        {
            self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
        }
    }

    fn insert_completed(&mut self, entry: KittyImage) {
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
