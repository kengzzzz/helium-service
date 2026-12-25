use std::{collections::HashMap, sync::Arc};

use tokio::sync::Mutex;

use crate::ubo::urls::join_source_relative;

#[derive(Default, Clone)]
pub(crate) struct Allowlist {
    inner: Arc<Mutex<AllowlistInner>>,
}

#[derive(Default)]
struct AllowlistInner {
    paths: HashMap<String, Vec<String>>,
    parents: HashMap<String, Vec<String>>,
    patch_sources: HashMap<String, Vec<String>>,
}

impl Allowlist {
    /// A newer manifest wins over an older one, so mirrors it dropped are no longer used.
    pub(crate) async fn add_manifest(&self, parent: &str, entries: HashMap<String, Vec<String>>) {
        let mut inner = self.inner.lock().await;
        for path in entries.keys() {
            inner.paths.remove(path);
        }
        inner.add_entries(parent, entries);
    }

    pub(crate) async fn add_entries(&self, parent: &str, entries: HashMap<String, Vec<String>>) {
        self.inner.lock().await.add_entries(parent, entries);
    }

    pub(crate) async fn get_urls_for_path(&self, path: &str) -> Option<Vec<String>> {
        self.inner.lock().await.paths.get(path).cloned()
    }
}

impl Allowlist {
    pub(crate) async fn set_patch_sources(&self, sources: HashMap<String, Vec<String>>) {
        self.inner.lock().await.patch_sources = sources;
    }

    /// uBlock resolves a list's `../patches/<version>.patch` against `<id>/<hash>/<hash>`,
    /// which gives `<id>/patches/<version>.patch`. The version is the one of the client's
    /// own list, so it is often older than anything this process has fetched.
    pub(crate) async fn get_patch_urls(&self, path: &str) -> Option<Vec<String>> {
        let (id, file) = path.split_once("/patches/")?;
        if !is_patch_file(file) {
            return None;
        }
        let relative = format!("../patches/{file}");
        let inner = self.inner.lock().await;
        let urls = inner
            .patch_sources
            .get(id)?
            .iter()
            .filter_map(|base| join_source_relative(base, &relative))
            .collect::<Vec<_>>();
        (!urls.is_empty()).then_some(urls)
    }
}

fn is_patch_file(file: &str) -> bool {
    file.strip_suffix(".patch").is_some_and(|version| {
        version.split('.').count() == 4
            && version.split('.').all(|part| {
                (1..=4).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_digit())
            })
    })
}

impl AllowlistInner {
    fn add_entries(&mut self, parent: &str, entries: HashMap<String, Vec<String>>) {
        if let Some(paths) = self.parents.remove(parent) {
            for path in paths {
                self.paths.remove(&path);
            }
        }

        self.parents
            .insert(parent.to_string(), entries.keys().cloned().collect());
        for (path, urls) in entries {
            if let Some(existing) = self.paths.get(&path) {
                if *existing != urls {
                    eprintln!("WARN: urls are already defined for {path}, skipping");
                }
                continue;
            }
            self.paths.insert(path, urls);
        }
    }
}
