//! The last few clips sent or received, for copying again from the window.
//!
//! Saved in the config folder when given one: `history/history.json` for the
//! list and text, with each image beside it as `<id>.png`. Kept in memory
//! otherwise, as in tests.
use crate::clipboard::Content;
use crate::hub::unix_now;
use crate::protocol::is_valid_clip_id;
use anyhow::{Context, Result};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

pub const LIMIT: usize = 20;
const HISTORY_BYTES: u64 = 256 * 1024 * 1024;
/// Longest text shown on a card. The full text is copied.
const PREVIEW_CHARS: usize = 400;
/// Thumbnails are at most this many pixels on their long side.
const THUMBNAIL: u32 = 360;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Sent,
    Received,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Entry {
    id: String,
    at: u64,
    direction: Direction,
    /// Who it came from, for received clips.
    #[serde(default)]
    from: Option<String>,
    /// Nil for images.
    #[serde(default)]
    text: Option<String>,
    #[serde(skip)]
    bytes: u64,
}

#[derive(Default)]
pub struct History {
    entries: VecDeque<Entry>,
    /// Image bytes when not saving to disk.
    images: HashMap<String, Arc<[u8]>>,
    /// Thumbnails as data URLs, made once per image.
    thumbnails: HashMap<String, Option<String>>,
    pending: HashMap<String, Arc<OnceLock<Option<String>>>>,
    worker: Option<std::thread::JoinHandle<()>>,
    dir: Option<PathBuf>,
    /// Changes whenever the list does, so the window knows to redraw it.
    pub version: u64,
}

impl History {
    /// Loads a saved history from `dir`, and keeps saving there.
    pub fn open(dir: PathBuf) -> Self {
        let mut entries: VecDeque<Entry> = std::fs::read(dir.join("history.json"))
            .ok()
            .and_then(|json| serde_json::from_slice(&json).ok())
            .unwrap_or_default();
        entries.retain(|entry| is_valid_clip_id(&entry.id));
        let mut history = Self {
            entries,
            dir: Some(dir),
            version: 1,
            ..Self::default()
        };
        let dir = history.dir.as_ref().unwrap();
        for entry in &mut history.entries {
            entry.bytes = match &entry.text {
                Some(text) => text.len() as u64,
                None => std::fs::metadata(dir.join(format!("{}.png", entry.id)))
                    .map_or(0, |metadata| metadata.len()),
            };
        }
        history.remove_strays();
        if history.trim(HISTORY_BYTES) {
            history.changed();
        }
        history
    }

    pub fn add(&mut self, direction: Direction, from: Option<String>, id: &str, content: &Content) {
        if !is_valid_clip_id(id) {
            return;
        }
        let text = match content {
            Content::Text(text) => Some(text.clone()),
            Content::Image(png) => {
                if let Err(error) = self.save_image(id, png) {
                    eprintln!("couldn't save an image to the history: {error:#}");
                    return;
                }
                None
            }
        };
        if let Some(index) = self.entries.iter().position(|entry| entry.id == id) {
            self.entries.remove(index);
            if text.is_some() {
                self.forget_image(id);
            } else {
                self.pending.remove(id);
                self.thumbnails.remove(id);
            }
        }
        self.entries.push_front(Entry {
            bytes: match content {
                Content::Text(text) => text.len() as u64,
                Content::Image(png) => png.len() as u64,
            },
            id: id.to_owned(),
            at: unix_now(),
            direction,
            from,
            text,
        });
        self.trim(HISTORY_BYTES);
        self.changed();
    }

    /// Deletes saved images the list doesn't mention, and half-written lists,
    /// as a crash can leave. Otherwise they'd stay on disk where nothing in
    /// the window shows or removes them, even after Clear All.
    fn remove_strays(&self) {
        let Some(files) = self.dir.as_ref().and_then(|dir| std::fs::read_dir(dir).ok()) else {
            return;
        };
        for path in files.flatten().map(|file| file.path()) {
            let half_written = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(".history.json.") && name.ends_with(".tmp"));
            let stray = half_written
                || path.extension().is_some_and(|extension| extension == "png")
                && path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .is_some_and(|id| {
                        is_valid_clip_id(id)
                            && !self
                                .entries
                                .iter()
                                .any(|entry| entry.id == id && entry.text.is_none())
                    });
            if stray {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    fn trim(&mut self, budget: u64) -> bool {
        let mut remaining = budget;
        let keep = self
            .entries
            .iter()
            .take(LIMIT)
            .take_while(|entry| {
                if entry.bytes > remaining {
                    return false;
                }
                remaining -= entry.bytes;
                true
            })
            .count();
        let removed = self.entries.split_off(keep);
        for entry in &removed {
            self.forget_image(&entry.id);
        }
        !removed.is_empty()
    }

    fn save_image(&mut self, id: &str, png: &[u8]) -> Result<()> {
        match &self.dir {
            Some(dir) => {
                let path = image_path(dir, id).context("invalid clip ID")?;
                private_dir(dir)?;
                crate::config::write_private(&path, png)?;
            }
            None => {
                self.images.insert(id.to_owned(), Arc::from(png));
            }
        }
        Ok(())
    }

    fn forget_image(&mut self, id: &str) {
        self.images.remove(id);
        self.pending.remove(id);
        self.thumbnails.remove(id);
        if let Some(path) = self.dir.as_ref().and_then(|dir| image_path(dir, id)) {
            let _ = std::fs::remove_file(path);
        }
    }

    /// The full clip, for copying again.
    pub fn content(&self, id: &str) -> Result<Content> {
        let entry = self
            .entries
            .iter()
            .find(|entry| entry.id == id)
            .context("that clip is no longer in the history")?;
        if let Some(text) = &entry.text {
            return Ok(Content::Text(text.clone()));
        }
        Ok(Content::Image(
            self.image(id).context("that image is gone")?,
        ))
    }

    fn image(&self, id: &str) -> Option<Vec<u8>> {
        match &self.dir {
            Some(dir) => std::fs::read(image_path(dir, id)?).ok(),
            None => self.images.get(id).map(|png| png.to_vec()),
        }
    }

    pub fn remove(&mut self, id: &str) {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.id != id);
        if self.entries.len() != before {
            self.forget_image(id);
            self.changed();
        }
    }

    pub fn clear(&mut self) {
        let ids: Vec<String> = self.entries.drain(..).map(|entry| entry.id).collect();
        ids.iter().for_each(|id| self.forget_image(id));
        self.remove_strays();
        self.changed();
    }

    fn changed(&mut self) {
        self.version += 1;
        if let Some(dir) = &self.dir {
            let result = private_dir(dir)
                .and_then(|()| Ok(serde_json::to_vec(&self.entries)?))
                .and_then(|json| crate::config::write_private_atomic(&dir.join("history.json"), &json));
            if let Err(error) = result {
                eprintln!("couldn't save the history: {error:#}");
            }
        }
    }

    /// The list for the window, with text cut short and images as thumbnails.
    pub fn to_json(&self) -> Value {
        let items: Vec<Value> = self
            .entries
            .iter()
            .map(|entry| {
                let (preview, long) = match &entry.text {
                    Some(text) => {
                        let preview: String = text.chars().take(PREVIEW_CHARS).collect();
                        let long = preview.len() < text.len();
                        (Some(preview), long)
                    }
                    None => (None, false),
                };
                let thumbnail = self.thumbnails.get(&entry.id);
                json!({
                    "id": entry.id,
                    "at": entry.at,
                    "direction": entry.direction,
                    "from": entry.from,
                    "text": preview,
                    "long": long,
                    "thumbnail": thumbnail,
                })
            })
            .collect();
        Value::Array(items)
    }

    pub fn refresh_thumbnails(&mut self) {
        self.pending.retain(|id, slot| {
            let Some(result) = slot.get() else {
                return true;
            };
            self.thumbnails.insert(id.clone(), result.clone());
            self.version += 1;
            false
        });
        if self
            .worker
            .as_ref()
            .is_some_and(|worker| !worker.is_finished())
        {
            return;
        }
        let mut jobs = Vec::new();
        for entry in &self.entries {
            let id = &entry.id;
            if entry.text.is_some()
                || self.thumbnails.contains_key(id)
                || self.pending.contains_key(id)
            {
                continue;
            }
            let slot = self.pending.entry(id.clone()).or_default();
            let path = self.dir.as_ref().map(|dir| dir.join(format!("{id}.png")));
            jobs.push((Arc::downgrade(slot), path, self.images.get(id).cloned()));
        }
        if !jobs.is_empty() {
            self.worker = Some(std::thread::spawn(move || {
                for (slot, path, bytes) in jobs {
                    let Some(slot) = slot.upgrade() else { continue };
                    let result = match path {
                        Some(path) => std::fs::File::open(path)
                            .ok()
                            .and_then(|file| make_thumbnail(std::io::BufReader::new(file)).ok()),
                        None => {
                            bytes.and_then(|png| make_thumbnail(std::io::Cursor::new(png)).ok())
                        }
                    };
                    let _ = slot.set(result);
                }
            }));
        }
    }
}

fn image_path(dir: &Path, id: &str) -> Option<PathBuf> {
    is_valid_clip_id(id).then(|| dir.join(format!("{id}.png")))
}

/// Clips can be anything copied, so only this user may read them. On
/// Windows, %APPDATA% is already private to the user.
fn private_dir(dir: &std::path::Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn make_thumbnail(reader: impl std::io::BufRead + std::io::Seek) -> Result<String> {
    use image::ImageDecoder;
    let mut reader = image::ImageReader::with_format(reader, image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    let budget = 128 * 1024 * 1024;
    limits.max_alloc = Some(budget);
    limits.max_image_width = Some(32768);
    limits.max_image_height = Some(32768);
    reader.limits(limits);
    let decoder = reader.into_decoder()?;
    let (width, height) = decoder.dimensions();
    anyhow::ensure!(
        u64::from(width) * u64::from(height) <= budget / 4 && decoder.total_bytes() <= budget,
        "thumbnail exceeds decode budget"
    );
    let image = image::DynamicImage::from_decoder(decoder)?;
    let small = if image.width().max(image.height()) > THUMBNAIL {
        image.thumbnail(THUMBNAIL, THUMBNAIL)
    } else {
        image
    };
    let mut out = std::io::Cursor::new(Vec::new());
    small.write_to(&mut out, image::ImageFormat::Png)?;
    Ok(format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(out.into_inner())
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let image = image::RgbaImage::from_pixel(width, height, image::Rgba([200, 0, 0, 255]));
        let mut out = std::io::Cursor::new(Vec::new());
        image.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn keeps_the_newest_and_drops_the_oldest() {
        let mut history = History::default();
        for n in 0..LIMIT + 5 {
            history.add(
                Direction::Sent,
                None,
                &n.to_string(),
                &Content::Text(format!("clip {n}")),
            );
        }
        let items = history.to_json();
        let items = items.as_array().unwrap();
        assert_eq!(items.len(), LIMIT);
        assert_eq!(items[0]["text"], format!("clip {}", LIMIT + 4));
        assert!(history.content("0").is_err());
    }

    #[test]
    fn byte_budget_evicts_old_images_and_pending_thumbnails() {
        let mut history = History::default();
        let image = Content::Image(png(10, 10));
        history.add(Direction::Sent, None, "a1", &image);
        history.refresh_thumbnails();
        history.add(Direction::Sent, None, "a2", &image);
        let budget = history.entries[0].bytes;
        assert!(history.trim(budget));
        assert!(!history.images.contains_key("a1"));
        assert!(!history.pending.contains_key("a1"));
        history.worker.take().unwrap().join().unwrap();
        history.refresh_thumbnails();
        assert!(!history.thumbnails.contains_key("a1"));
        assert_eq!(history.content("a2").unwrap(), image);
        history.worker.take().unwrap().join().unwrap();
    }

    #[test]
    fn images_missing_from_the_list_are_deleted() {
        let dir = std::env::temp_dir().join(format!("copyblip-strays-{}", rand::random::<u64>()));
        let mut history = History::open(dir.clone());
        history.add(Direction::Sent, None, "a1", &Content::Image(png(4, 4)));
        std::fs::write(dir.join("b2.png"), b"stray").unwrap();
        std::fs::write(dir.join(".history.json.1.ab.tmp"), b"stray").unwrap();
        std::fs::write(dir.join("Not a clip.png"), b"not ours").unwrap();
        let mut history = History::open(dir.clone());
        assert!(dir.join("a1.png").exists());
        assert!(!dir.join("b2.png").exists());
        assert!(!dir.join(".history.json.1.ab.tmp").exists());
        assert!(dir.join("Not a clip.png").exists());

        std::fs::write(dir.join("c3.png"), b"stray").unwrap();
        history.clear();
        assert!(!dir.join("a1.png").exists());
        assert!(!dir.join("c3.png").exists());

        // A damaged list doesn't leave its images behind either.
        history.add(Direction::Sent, None, "d4", &Content::Image(png(4, 4)));
        std::fs::write(dir.join("history.json"), b"[{").unwrap();
        History::open(dir.clone());
        assert!(!dir.join("d4.png").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn invalid_ids_cannot_access_images_or_survive_a_reload() {
        let root = std::env::temp_dir().join(format!("copyblip-history-{}", rand::random::<u64>()));
        let dir = root.join("history");
        std::fs::create_dir_all(&dir).unwrap();
        let outside = root.join("outside.png");
        std::fs::write(&outside, b"original").unwrap();
        let absolute = root.join("outside");
        let ids = ["../outside", absolute.to_str().unwrap()];
        let mut index = vec![json!({"id": "f", "at": 0, "direction": "sent", "text": "keep"})];
        for id in ids {
            index.push(json!({"id": id, "at": 0, "direction": "received"}));
        }
        std::fs::write(
            dir.join("history.json"),
            serde_json::to_vec(&index).unwrap(),
        )
        .unwrap();

        let mut history = History::open(dir);
        assert_eq!(history.entries.len(), 1);
        assert_eq!(history.content("f").unwrap(), Content::Text("keep".into()));
        for id in ids {
            assert!(history.save_image(id, b"replacement").is_err());
            assert!(history.image(id).is_none());
            history.forget_image(id);
        }
        history.clear();
        assert_eq!(std::fs::read(outside).unwrap(), b"original");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn images_get_thumbnails_and_copy_back_in_full() {
        let dir = std::env::temp_dir().join(format!("copyblip-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut history = History::open(dir.clone());
        let big = png(1200, 600);
        history.add(
            Direction::Received,
            Some("PC".into()),
            "abc",
            &Content::Image(big.clone()),
        );
        history.refresh_thumbnails();
        assert!(history.to_json()[0]["thumbnail"].is_null());
        history.worker.take().unwrap().join().unwrap();
        history.refresh_thumbnails();
        let items = history.to_json();
        assert!(
            items[0]["thumbnail"]
                .as_str()
                .unwrap()
                .starts_with("data:image/png;base64,")
        );
        assert_eq!(items[0]["from"], "PC");
        assert_eq!(history.content("abc").unwrap(), Content::Image(big));

        // Survives a restart.
        let mut reopened = History::open(dir.clone());
        assert_eq!(reopened.to_json().as_array().unwrap().len(), 1);
        reopened.clear();
        assert!(!dir.join("abc.png").exists());
        assert!(
            History::open(dir.clone())
                .to_json()
                .as_array()
                .unwrap()
                .is_empty()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn long_text_is_cut_short_for_the_card_only() {
        let mut history = History::default();
        let long = "x".repeat(PREVIEW_CHARS + 50);
        history.add(Direction::Sent, None, "a", &Content::Text(long.clone()));
        let items = history.to_json();
        assert_eq!(items[0]["text"].as_str().unwrap().len(), PREVIEW_CHARS);
        assert_eq!(items[0]["long"], true);
        assert_eq!(history.content("a").unwrap(), Content::Text(long));
    }
}
