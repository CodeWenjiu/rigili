use std::{collections::VecDeque, sync::Arc};

const ENCODED_BUDGET: usize = 8 * 1024 * 1024;
const MAX_ITEM_BYTES: usize = 256 * 1024;
const MAX_ENTRIES: usize = 384;

#[derive(Default)]
pub(crate) struct EncodedCache {
    entries: VecDeque<(String, Arc<[u8]>)>,
    bytes: usize,
}

impl EncodedCache {
    pub(crate) fn get(&mut self, target: &str) -> Option<Arc<[u8]>> {
        let index = self.entries.iter().position(|(url, _)| url == target)?;
        let entry = self.entries.remove(index)?;
        let data = Arc::clone(&entry.1);
        self.entries.push_back(entry);
        Some(data)
    }

    pub(crate) fn insert(&mut self, target: String, data: Arc<[u8]>) {
        self.store(target, data, MAX_ITEM_BYTES);
    }

    pub(crate) fn insert_picture(&mut self, target: String, data: Arc<[u8]>) {
        self.store(target, data, ENCODED_BUDGET);
    }

    fn store(&mut self, target: String, data: Arc<[u8]>, max_bytes: usize) {
        if data.is_empty() || data.len() > max_bytes {
            return;
        }
        if let Some(index) = self.entries.iter().position(|(url, _)| url == &target)
            && let Some((_, old)) = self.entries.remove(index)
        {
            self.bytes -= old.len();
        }
        self.bytes += data.len();
        self.entries.push_back((target, data));
        self.trim(ENCODED_BUDGET);
    }

    pub(crate) fn trim(&mut self, budget: usize) {
        while self.bytes > budget || self.entries.len() > MAX_ENTRIES {
            let Some((_, data)) = self.entries.pop_front() else {
                break;
            };
            self.bytes -= data.len();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_hot_bytes_and_accounts_for_replacements() {
        let mut cache = EncodedCache::default();
        let data: Arc<[u8]> = Arc::from([1; 12]);
        cache.insert("hot".into(), data.clone());
        cache.insert("cold".into(), Arc::from([2; 8]));
        assert!(cache.get("hot").is_some_and(|hit| Arc::ptr_eq(&data, &hit)));
        cache.trim(12);
        assert!(cache.get("cold").is_none());
        cache.insert("hot".into(), Arc::from([3; 5]));
        assert_eq!(cache.bytes, 5);
        assert_eq!(cache.entries.len(), 1);
        cache.trim(0);
        assert_eq!(cache.bytes, 0);
    }

    #[test]
    fn original_picture_bytes_survive_the_normal_item_limit() {
        let mut cache = EncodedCache::default();
        let original: Arc<[u8]> = vec![7; MAX_ITEM_BYTES + 1].into();
        cache.insert_picture("picture".into(), original.clone());
        cache.insert("avatar".into(), Arc::from([1]));
        assert!(
            cache
                .get("picture")
                .is_some_and(|hit| Arc::ptr_eq(&hit, &original))
        );
        cache.insert_picture("huge".into(), vec![1; ENCODED_BUDGET + 1].into());
        assert!(cache.get("huge").is_none());
        cache.trim(MAX_ITEM_BYTES);
        assert!(cache.get("picture").is_none());
    }

    #[test]
    fn bounds_items_entries_and_total_bytes() {
        let mut cache = EncodedCache::default();
        cache.insert("oversize".into(), vec![0; MAX_ITEM_BYTES + 1].into());
        assert!(cache.entries.is_empty());
        for id in 0..=MAX_ENTRIES {
            cache.insert(id.to_string(), Arc::from([1]));
        }
        assert_eq!(cache.entries.len(), MAX_ENTRIES);
        assert!(cache.get("0").is_none());
        for id in 0..=ENCODED_BUDGET / MAX_ITEM_BYTES {
            cache.insert(id.to_string(), vec![2; MAX_ITEM_BYTES].into());
        }
        assert_eq!(cache.bytes, ENCODED_BUDGET);
        assert!(cache.get("0").is_none());
    }
}
