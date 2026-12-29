//! How many tasks each helper has, counted together by all who hand out tasks on this computer.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

/// Clones share the count.
#[derive(Clone, Default)]
pub struct Places(Arc<Mutex<BTreeMap<String, usize>>>);

impl Places {
    /// How many tasks this helper has now.
    pub fn count(&self, name: &str) -> usize {
        self.0.lock().unwrap().get(name).copied().unwrap_or(0)
    }

    /// A place for one more task, if this helper has fewer than `most`.
    pub fn take(&self, name: &str, most: usize) -> Option<Taken> {
        let mut all = self.0.lock().unwrap();
        let count = all.get(name).copied().unwrap_or(0);
        (count < most).then(|| {
            all.insert(name.into(), count + 1);
            Taken {
                places: self.clone(),
                name: name.into(),
            }
        })
    }
}

/// A place that is free again once this is gone.
pub struct Taken {
    places: Places,
    name: String,
}

impl Drop for Taken {
    fn drop(&mut self) {
        let mut all = self.places.0.lock().unwrap();
        if let Some(count) = all.get_mut(&self.name) {
            *count -= 1;
            if *count == 0 {
                all.remove(&self.name);
            }
        }
    }
}
