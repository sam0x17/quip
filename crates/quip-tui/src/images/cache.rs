//! The images the client has made ready, least recently used first, each with the ID the
//! terminal knows it by. The images the view wants stay; the others are kept within the
//! reference agent's bounds for the images a terminal holds: 16 images, 32 MiB of transmission
//! and 64 MiB decoded.

use super::Prepared;
use std::sync::Arc;

/// The most images kept that the view does not want.
pub(crate) const MAX_IMAGES: usize = 16;
/// The most base64 bytes kept of images the view does not want.
pub(crate) const MAX_TRANSMISSION_BYTES: u64 = 32 * 1024 * 1024;
/// The most decoded bytes, four a pixel, kept of images the view does not want.
pub(crate) const MAX_DECODED_BYTES: u64 = 64 * 1024 * 1024;

/// The largest image ID: Konsole reads IDs as signed 32-bit integers.
const MAX_ID: u32 = 0x7fff_ffff;

struct Entry {
    key: Arc<str>,
    id: u32,
    image: Arc<Prepared>,
}

pub(crate) struct Cache {
    entries: Vec<Entry>,
    next_id: u32,
}

impl Cache {
    /// IDs are given from `first_id` on, so that two clients on one terminal rarely share one.
    pub(crate) fn new(first_id: u32) -> Self {
        Self {
            entries: Vec::new(),
            next_id: first_id.clamp(1, MAX_ID),
        }
    }

    /// The image stored under `key` and its ID, now the most recently used.
    pub(crate) fn get(&mut self, key: &str) -> Option<(u32, Arc<Prepared>)> {
        let at = self.entries.iter().position(|entry| &*entry.key == key)?;
        let entry = self.entries.remove(at);
        let found = (entry.id, entry.image.clone());
        self.entries.push(entry);
        Some(found)
    }

    pub(crate) fn contains(&self, key: &str) -> bool {
        self.entries.iter().any(|entry| &*entry.key == key)
    }

    /// Measuring off-screen queue rows must not promote them in the cache.
    pub(crate) fn dimensions(&self, key: &str) -> Option<super::ImageDimensions> {
        self.entries
            .iter()
            .find(|entry| &*entry.key == key)
            .map(|entry| entry.image.dimensions)
    }

    /// The keys of the images stored.
    pub(crate) fn keys(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|entry| &*entry.key)
    }

    /// Store `image` under `key` as the most recently used, with a new ID, which is returned.
    pub(crate) fn insert(&mut self, key: Arc<str>, image: Arc<Prepared>) -> u32 {
        self.entries.retain(|entry| entry.key != key);
        let id = self.new_id();
        self.entries.push(Entry { key, id, image });
        id
    }

    /// An ID no image in the cache was given, for an image shown under an ID of its own.
    pub(crate) fn new_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = if id >= MAX_ID { 1 } else { id + 1 };
        id
    }

    /// Drop the least recently used images that `wanted` does not name until the others are
    /// within the bounds. Returns the IDs dropped.
    pub(crate) fn trim(&mut self, wanted: impl Fn(&str) -> bool) -> Vec<u32> {
        let unwanted = |entry: &Entry| !wanted(&entry.key);
        let mut count = 0;
        let mut transmission = 0;
        let mut decoded = 0;
        for entry in self.entries.iter().filter(|entry| unwanted(entry)) {
            count += 1;
            transmission += entry.image.base64.len() as u64;
            decoded += entry.image.decoded_bytes();
        }
        let mut dropped = Vec::new();
        let mut index = 0;
        while index < self.entries.len()
            && (count > MAX_IMAGES
                || transmission > MAX_TRANSMISSION_BYTES
                || decoded > MAX_DECODED_BYTES)
        {
            if !unwanted(&self.entries[index]) {
                index += 1;
                continue;
            }
            let entry = self.entries.remove(index);
            count -= 1;
            transmission -= entry.image.base64.len() as u64;
            decoded -= entry.image.decoded_bytes();
            dropped.push(entry.id);
        }
        dropped
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::image::ImageDimensions;

    fn image(base64: usize, width: u32, height: u32) -> Arc<Prepared> {
        Arc::new(Prepared {
            base64: "A".repeat(base64).into(),
            dimensions: ImageDimensions { width, height },
        })
    }

    #[test]
    fn images_get_ids_in_turn_and_wrap_below_the_signed_limit() {
        let mut cache = Cache::new(MAX_ID - 1);
        assert_eq!(cache.insert("a".into(), image(4, 1, 1)), MAX_ID - 1);
        assert_eq!(cache.insert("b".into(), image(4, 1, 1)), MAX_ID);
        assert_eq!(cache.insert("c".into(), image(4, 1, 1)), 1);
        assert_eq!(cache.get("b").map(|(id, _)| id), Some(MAX_ID));
        assert!(cache.get("z").is_none());
        assert_eq!(Cache::new(0).insert("a".into(), image(4, 1, 1)), 1);
    }

    #[test]
    fn at_most_sixteen_images_stay_out_of_view_least_recently_used_first() {
        let mut cache = Cache::new(1);
        for index in 0..18 {
            cache.insert(index.to_string().into(), image(4, 1, 1));
        }
        // Using the first keeps it; the next two oldest go.
        assert!(cache.get("0").is_some());
        assert_eq!(cache.trim(|_| false), [2, 3]);
        assert_eq!(cache.len(), 16);
        assert!(cache.contains("0") && !cache.contains("1") && !cache.contains("2"));
        // Images in view do not count and are never dropped.
        for index in 18..20 {
            cache.insert(index.to_string().into(), image(4, 1, 1));
        }
        assert!(cache.trim(|key| key == "18" || key == "19").is_empty());
        assert_eq!(cache.trim(|key| key == "19"), [4]);
    }

    #[test]
    fn transmission_and_decoded_bytes_are_bounded_out_of_view() {
        let mut cache = Cache::new(1);
        let half = (MAX_TRANSMISSION_BYTES / 2) as usize;
        cache.insert("a".into(), image(half, 1, 1));
        cache.insert("b".into(), image(half, 1, 1));
        assert!(cache.trim(|_| false).is_empty());
        cache.insert("c".into(), image(1, 1, 1));
        assert_eq!(cache.trim(|_| false), [1]);
        // 4096 x 4096 pixels decode to 64 MiB, so a second such image out of view is one too
        // many.
        let mut cache = Cache::new(1);
        cache.insert("a".into(), image(4, 4096, 4096));
        assert!(cache.trim(|_| false).is_empty());
        cache.insert("b".into(), image(4, 1, 1));
        assert_eq!(cache.trim(|_| false), [1]);
        assert!(cache.contains("b"));
    }
}
