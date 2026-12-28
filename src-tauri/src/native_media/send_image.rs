//! Reads for native prompt preparation. All admissions end here, before a
//! caption or a canvas conversion is requested from the page.

use super::ipc::NativeMediaIpcState;
use super::provider_image::{answer_held, Converted, Held, ProviderImage, Settings, MEMORY_BUDGET_BYTES};
use crate::native_services::assets::AssetSource;
use crate::persistent_store::PersistentStoreState;
use risunest_ir::Budget;
use std::sync::{atomic::AtomicBool, Arc};
use tauri::{AppHandle, Manager, Runtime};

#[derive(Clone, Copy)]
pub(crate) struct SendImageSettings {
    pub quality: u8,
    pub still_frame: bool,
    pub low_spec: bool,
    pub image_input: bool,
    /// Read the stored image without a conversion for a provider.
    pub original: bool,
}

#[derive(Debug)]
pub(crate) enum SendMedia {
    Missing,
    Caption,
    Stored { kind: String, mime: String, bytes: Vec<u8>, width: Option<i64>, height: Option<i64> },
    Unsupported { mime: String, bytes: Vec<u8>, width: Option<i64>, height: Option<i64> },
    Converted { bytes: Vec<u8>, width: u32, height: u32 },
}

pub(crate) fn read_for_send<R: Runtime>(
    app: &AppHandle<R>, key: &str, asset: bool, settings: SendImageSettings,
    budget: &Budget, cancel: Arc<AtomicBool>, max_bytes: usize,
) -> Result<SendMedia, String> {
    let state = app.state::<PersistentStoreState>();
    let operation = state.admit_native_job_operation().map_err(|error| error.to_string())?;
    state.cancel_on_device_maintenance(&cancel).map_err(|error| error.to_string())?;
    let kind = if asset { "asset" } else { "inlay" };
    let Some(source) = AssetSource::lookup(state, &operation, kind, key, budget, cancel)? else {
        return Ok(SendMedia::Missing);
    };
    let alias = &source.alias;
    let kind = alias.inlay_type.as_deref().unwrap_or("asset");
    let image = kind == "image";
    let caption = image && !settings.image_input;
    let source_limit = if image { MEMORY_BUDGET_BYTES } else { max_bytes as u64 };
    if !caption && source.size > source_limit {
        return Err("request-size-limit".into());
    }
    let Some(file) = source.open()? else { return Ok(SendMedia::Missing) };
    if caption { return Ok(SendMedia::Caption) }
    let ipc = (image && !settings.original).then(|| app.state::<NativeMediaIpcState>());
    let _processing = ipc.as_ref().map(|ipc| ipc.lock_processing()).transpose()?;
    let bytes = source.read(file)?;
    let (width, height) = (alias.width, alias.height);
    if let Some(ipc) = ipc.as_ref() {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            prepare_image(ipc, &source, &bytes, settings)
        }));
        match result {
            Ok(Ok(Some(Converted { data, width, height }))) => {
                if data.len() > max_bytes { return Err("request-size-limit".into()) }
                return Ok(SendMedia::Converted { bytes: data, width, height });
            }
            Ok(Ok(None)) => {}
            _ => return Ok(SendMedia::Unsupported { mime: alias.mime.clone(), bytes, width, height }),
        }
    }
    if bytes.len() > max_bytes { return Err("request-size-limit".into()) }
    Ok(SendMedia::Stored { kind: kind.to_owned(), mime: alias.mime.clone(), bytes, width, height })
}

// The provider decision runs even on a cache hit. Dimensions and MIME may
// change independently of the object, making the original readable as-is.
fn prepare_image(
    ipc: &NativeMediaIpcState, source: &AssetSource<'_>, bytes: &[u8], settings: SendImageSettings,
) -> Result<Option<Converted>, ()> {
    let alias = &source.alias;
    let key = CacheKey {
        key: alias.key.clone(),
        hash: alias.object_hash.clone().ok_or(())?,
        quality: settings.quality.clamp(1, 100),
        still_frame: settings.still_frame,
    };
    let limit = if settings.low_spec { 4 << 20 } else { 16 << 20 };
    let known = ipc.send_images.lock().unwrap_or_else(|err| err.into_inner()).get(&key, limit);
    let options = Settings { quality: key.quality, still_frame: key.still_frame };
    let reuse = known.as_ref().map(|_| key.hash.as_str());
    match answer_held(alias, &key.hash, source.size, bytes, options, reuse) {
        Held::Answer(ProviderImage::Stored { .. }) => Ok(None),
        Held::Answer(ProviderImage::Reused { .. }) => known.map(Some).ok_or(()),
        Held::Answer(_) => Err(()),
        Held::Converted(image) => {
            ipc.send_images.lock().unwrap_or_else(|err| err.into_inner()).insert(key, &image, limit);
            Ok(Some(image))
        }
    }
}

#[derive(PartialEq)]
struct CacheKey {
    key: String,
    hash: String,
    quality: u8,
    still_frame: bool,
}

#[derive(Default)]
pub(super) struct ImageCache(Vec<(CacheKey, Converted)>);

impl ImageCache {
    const ENTRIES: usize = 16;

    fn weight(key: &CacheKey, image: &Converted) -> usize {
        key.key.len() + key.hash.len() + image.data.len() + std::mem::size_of::<(CacheKey, Converted)>()
    }

    fn trim(&mut self, limit: usize) {
        let mut bytes: usize = self.0.iter().map(|(key, image)| Self::weight(key, image)).sum();
        while self.0.len() > Self::ENTRIES || bytes > limit {
            let (key, image) = self.0.remove(0);
            bytes -= Self::weight(&key, &image);
        }
    }

    fn get(&mut self, key: &CacheKey, limit: usize) -> Option<Converted> {
        self.trim(limit);
        let index = self.0.iter().position(|(candidate, _)| candidate == key)?;
        let entry = self.0.remove(index);
        let result = entry.1.clone();
        self.0.push(entry);
        Some(result)
    }

    fn insert(&mut self, key: CacheKey, image: &Converted, limit: usize) {
        if Self::weight(&key, image) > limit { return }
        self.0.retain(|(existing, _)| existing != &key);
        self.0.push((key, image.clone()));
        self.trim(limit);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asset_repository::PayloadCas;
    use crate::native_generation::prepare::PREPARATION_LIMITS;
    use crate::server_sync::lww_tests::{drain_publications, local, put_asset, receive_available, LocalServerFixture};

    const SETTINGS: SendImageSettings = SendImageSettings {
        quality: 85, still_frame: true, low_spec: false, image_input: true, original: false,
    };

    fn budget() -> Budget { Budget::new(PREPARATION_LIMITS, Arc::default()).unwrap() }

    fn store_image(store: &mut crate::persistent_store::PersistentStore, key: &str, mime: &str, body: &[u8]) {
        let mut alias = put_asset(store, &format!("assets/{key}"), body);
        alias.key = key.into();
        alias.kind = "inlay".into();
        alias.inlay_type = Some("image".into());
        alias.mime = mime.into();
        alias.width = Some(6);
        alias.height = Some(4);
        store.commit_asset_alias(&alias, store.revision().unwrap()).unwrap();
    }

    #[test]
    fn send_images_work_while_all_transfers_are_busy() {
        let (root, mut store) = local();
        let still = crate::native_media::tests::encoded_fixture(image::ImageFormat::Png, 6, 4);
        let gif = crate::native_media::tests::animated_gif_fixture(&[50, 100], 6, 4);
        store_image(&mut store, "still", "image/png", &still);
        store_image(&mut store, "gif", "image/gif", &gif);
        let app = crate::test_app::mock_app();
        app.manage(PersistentStoreState::with_test_store(store));
        app.manage(NativeMediaIpcState::default());
        let ipc = app.state::<NativeMediaIpcState>();
        for _ in 0..4 { ipc.open_input_upload(root.path(), None).unwrap() }
        assert!(ipc.open_input_upload(root.path(), None).is_err());
        let held = ipc.held_transfers();
        let read = |key| read_for_send(app.handle(), key, false, SETTINGS, &budget(), Arc::default(), 4096).unwrap();
        assert!(matches!(read("still"), SendMedia::Stored { bytes, .. } if bytes == still));
        assert!(matches!(read("gif"), SendMedia::Converted { width: 6, height: 4, .. }));
        assert_eq!(ipc.held_transfers(), held);
    }

    #[test]
    fn send_reads_still_frames_and_originals() {
        let (_root, mut store) = local();
        let gif = crate::native_media::tests::animated_gif_fixture(&[50, 100], 6, 4);
        store_image(&mut store, "gif", "image/gif", &gif);
        store_image(&mut store, "unknown", "image/gif", b"unknown pixels");
        let app = crate::test_app::mock_app();
        app.manage(PersistentStoreState::with_test_store(store));
        app.manage(NativeMediaIpcState::default());
        let read = |key: &str, settings, limit| read_for_send(app.handle(), key, false, settings, &budget(), Arc::default(), limit);
        let SendMedia::Converted { bytes, width: 6, height: 4 } = read("gif", SETTINGS, 4096).unwrap()
            else { panic!("the first GIF frame should be converted") };
        assert_eq!(image::guess_format(&bytes).unwrap(), image::ImageFormat::WebP);
        assert!(matches!(read("gif", SETTINGS, bytes.len()).unwrap(),
            SendMedia::Converted { bytes: repeated, .. } if repeated == bytes));
        assert_eq!(read("gif", SETTINGS, bytes.len() - 1).unwrap_err(), "request-size-limit");
        assert!(matches!(read("gif", SendImageSettings { still_frame: false, ..SETTINGS }, gif.len()).unwrap(),
            SendMedia::Stored { bytes, width: Some(6), height: Some(4), .. } if bytes == gif));
        assert!(matches!(read("gif", SendImageSettings { image_input: false, ..SETTINGS }, 1).unwrap(), SendMedia::Caption));
        assert!(matches!(read("unknown", SETTINGS, 4096).unwrap(),
            SendMedia::Unsupported { bytes, .. } if bytes == b"unknown pixels"));
    }

    #[test]
    fn send_hydrates_a_remote_asset() {
        let server = LocalServerFixture::new();
        let (_first, mut origin) = local();
        let (_second, mut target) = local();
        let body = vec![42; 128 * 1024 + 17];
        let key = "assets/synthetic.png";
        let hash = put_asset(&mut origin, key, &body).object_hash.unwrap();
        drain_publications(&server.client(&origin), &mut origin, &[]).unwrap();
        receive_available(&server.client(&target), &mut target, &[]).unwrap();
        let cas = PayloadCas::new(target.repository_root()).unwrap();
        assert!(cas.stat_object(&hash).unwrap().is_none());
        let app = crate::test_app::mock_app();
        app.manage(PersistentStoreState::with_test_store(target));
        let oversized = read_for_send(app.handle(), key, true, SETTINGS, &budget(), Arc::default(), body.len() - 1);
        assert_eq!(oversized.unwrap_err(), "request-size-limit");
        assert!(cas.stat_object(&hash).unwrap().is_none(), "an oversized asset must stay remote");
        let result = read_for_send(app.handle(), key, true, SETTINGS, &budget(), Arc::default(), body.len()).unwrap();
        assert!(matches!(result, SendMedia::Stored { kind, bytes, .. } if kind == "asset" && bytes == body));
        assert_eq!(cas.read_object(&hash).unwrap().unwrap(), body);
    }

    #[test]
    fn send_distinguishes_absence_and_errors() {
        let (_root, mut store) = local();
        let key = "assets/synthetic.png";
        let hash = put_asset(&mut store, key, b"file").object_hash.unwrap();
        let path = PayloadCas::new(store.repository_root()).unwrap().object_path(&hash).unwrap().unwrap();
        let app = crate::test_app::mock_app();
        app.manage(PersistentStoreState::with_test_store(store));
        let read = |asset, limit, cancel| read_for_send(app.handle(), key, asset, SETTINGS, &budget(), cancel, limit);
        assert!(matches!(read(false, 4, Arc::default()).unwrap(), SendMedia::Missing));
        assert_eq!(read(true, 3, Arc::default()).unwrap_err(), "request-size-limit");
        assert_eq!(read(true, 4, Arc::new(AtomicBool::new(true))).unwrap_err(), "cancelled");
        std::fs::write(&path, b"truncated").unwrap();
        assert_eq!(read(true, 4, Arc::default()).unwrap_err(), "asset size mismatch");
        std::fs::remove_file(path).unwrap();
        assert!(matches!(read(true, 4, Arc::default()).unwrap(), SendMedia::Missing));
    }

    #[test]
    fn send_cache_evicts_by_recency_and_weight() {
        let mut cache = ImageCache::default();
        let key = |quality| CacheKey { key: "image".into(), hash: "hash".into(), quality, still_frame: true };
        let image = Converted { data: vec![1; 32], width: 2, height: 3 };
        let weight = ImageCache::weight(&key(1), &image);
        let limit = 2 * weight;
        cache.insert(key(1), &image, limit);
        cache.insert(key(2), &image, limit);
        assert!(cache.get(&key(1), limit).is_some());
        cache.insert(key(3), &image, limit);
        assert!(cache.get(&key(2), limit).is_none());
        assert!(cache.get(&key(1), weight).is_none());
        assert_eq!(cache.get(&key(3), weight).unwrap().data, image.data);
        for quality in 1..=17 { cache.insert(key(quality), &image, 100 * weight) }
        assert!(cache.get(&key(1), 100 * weight).is_none());
        assert!(cache.get(&key(2), 100 * weight).is_some());
    }
}
