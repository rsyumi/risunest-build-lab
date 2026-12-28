use super::selected_image_ext;
use std::io::Cursor;

fn classify(bytes: &[u8], name: &str, image: bool) -> Result<Option<&'static str>, String> {
    selected_image_ext(&mut Cursor::new(bytes), bytes.len() as u64, name, image)
}

#[test]
fn selected_headers_follow_magic_across_skipped_metadata() {
    let mut jpeg = vec![0xff, 0xd8, 0xff, 0xe1, 0xff, 0xff];
    jpeg.resize(4 + usize::from(u16::MAX), 0);
    jpeg.extend_from_slice(&include_bytes!("../../../../../tests/fixtures/images/still.jpg")[2..]);
    let mut avif = b"\0\0\0\x01free".to_vec();
    avif.extend_from_slice(&65536_u64.to_be_bytes());
    avif.resize(65536, 0);
    avif.extend_from_slice(include_bytes!("../../../../../tests/fixtures/images/still.avif"));

    for (bytes, ext) in [
        (jpeg.as_slice(), "jpg"),
        (avif.as_slice(), "avif"),
        (include_bytes!("../../../../../tests/fixtures/images/animated.gif").as_slice(), "gif"),
        (include_bytes!("../../../../../tests/fixtures/images/animated.webp").as_slice(), "webp"),
    ] {
        assert_eq!(classify(bytes, "wrong.PNG", true), Ok(Some(ext)), "selected header for {ext}");
    }
    assert_eq!(classify(b"body {}", "theme.CSS", false), Ok(None));
}

#[test]
fn selected_invalid_images_are_rejected() {
    for (bytes, name, image, reason) in [
        (b"body {}".as_slice(), "theme.CSS", true, "unsupported-image"),
        (b"unknown", "picture.JfIf", false, "unsupported-image"),
        (b"GIF89a", "clip.mp4", false, "damaged-image"),
        (b"\x89PNG\r\n\x1a\n", "picture.png", true, "damaged-image"),
        (b"\xff\xd8\xff\xe1\xff\xff", "picture.jpg", true, "damaged-image"),
        (b"RIFF\x30\0\0\0WEBPVP8X\x0a\0\0\0", "picture.webp", true, "damaged-image"),
        (b"\0\0\0\x14ftypavif", "picture.avif", true, "damaged-image"),
    ] {
        assert_eq!(classify(bytes, name, image), Err(reason.into()), "selected rejection for {name}");
    }
}

#[cfg(desktop)]
mod desktop {
    use super::super::prepare_selected;
    use crate::asset_repository::commands::{begin_page_job, release_job, DurableCasJobState};
    use crate::asset_repository::job_pins::{durable_cas_job_ids, CasJobKind, CasReleaseOutcome};
    use crate::asset_repository::PayloadCas;
    use crate::persistent_store::commands::{open_for_renderer, pds_commit_asset_alias, with_store_mut};
    use crate::persistent_store::{AssetAlias, PersistentStore, PersistentStoreState};
    use crate::test_app::MockApp;
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::{fs, path::Path};
    use tauri::utils::acl::resolved::{Resolved, ResolvedCommand};
    use tauri::{test::MockRuntime, Manager, Webview};
    use tauri_plugin_fs::FsExt;

    fn selection(root: &Path) -> (MockApp, Webview<MockRuntime>, String) {
        let mut context = tauri::test::mock_context(tauri::test::noop_assets());
        let mut scope = Resolved::default();
        scope.allowed_commands.insert("plugin:fs|read_file".into(), vec![ResolvedCommand {
            windows: vec!["main".parse().unwrap()],
            ..Default::default()
        }]);
        *context.runtime_authority_mut() = tauri::runtime_authority!(Default::default(), scope);
        let app = MockApp::new(tauri::test::mock_builder()
            .plugin(tauri_plugin_fs::init())
            .build(context).unwrap());
        app.manage(crate::app_paths::AppPaths {
            data: root.into(), data_entry: root.into(), webview: None,
            logs: root.join("logs"), cache: root.join("cache"), cleanup_control: root.join("cleanup"),
            tauri_derived: Vec::new(), install: None, integration: None,
        });
        app.manage(PersistentStoreState::unopened_without_purge());
        app.manage(DurableCasJobState::default());
        let window = tauri::WebviewWindowBuilder::new(app.handle(), "main", tauri::WebviewUrl::default())
            .build().unwrap();
        let webview: &Webview<_> = window.as_ref();
        open_for_renderer(app.handle(), &app.state(), Some("page")).unwrap();
        let session = begin_page_job(app.handle(), CasJobKind::DirectAssetOrInlayWrite, Some("page".into())).unwrap();
        (app, webview.clone(), session)
    }

    #[test]
    fn selected_image_survives_direct_commit_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join("chosen.jpg");
        let bytes = include_bytes!("../../../../../tests/fixtures/images/animated.png");
        let hash = hex::encode(Sha256::digest(bytes));
        let key = format!("assets/{hash}.png");
        fs::write(&path, bytes).unwrap();
        {
            let (app, view, session) = selection(root);
            app.fs_scope().allow_file(&path).unwrap();
            let prepare = || prepare_selected(&view, &session, "page", path.to_str().unwrap(), "chosen.jpg", None, false).unwrap();
            let first = serde_json::to_value(prepare()).unwrap();
            assert_eq!(first["imageExt"], "png", "selected response uses the detected extension");
            assert_eq!(first["prepared"]["contentHash"], hash);
            assert_eq!(first["prepared"]["byteSize"], bytes.len());
            assert_eq!(first["prepared"]["deduplicated"], false);
            assert_eq!(first.as_object().unwrap().len(), 2);
            assert_eq!(first["prepared"].as_object().unwrap().len(), 5);
            assert_eq!(serde_json::to_value(prepare()).unwrap()["prepared"]["deduplicated"], true);

            let state = app.state::<DurableCasJobState>();
            let mut jobs = state.jobs.lock().unwrap();
            let revision = with_store_mut(app.state(), |store| {
                jobs.get_mut(&session).unwrap().seal(store, 1)?;
                store.revision()
            }).unwrap();
            let alias: AssetAlias = serde_json::from_value(json!({
                "key": key, "objectHash": hash, "kind": "asset", "size": bytes.len(),
                "mime": "image/png", "name": "png", "ext": "png",
            })).unwrap();
            pds_commit_asset_alias(app.state(), alias, revision, None).unwrap();
            release_job(&mut jobs, root, &session, CasReleaseOutcome::Committed).unwrap();
        }
        assert!(durable_cas_job_ids(root).unwrap().is_empty());
        let reopened = PersistentStore::open(root).unwrap();
        let alias = reopened.read_asset_alias("asset", &key, None).unwrap().unwrap().value;
        assert_eq!(alias.object_hash.as_ref(), Some(&hash));
        assert_eq!(PayloadCas::new(root).unwrap().read_object(&hash).unwrap().unwrap(), bytes.as_slice());
        assert_eq!(reopened.query_asset_object_catalog(16, None).unwrap().items.len(), 1);
    }

    #[test]
    fn selected_source_is_bound_to_scope_and_job() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join("theme.css");
        let bytes = &b"body {}".repeat(10 * 1024);
        fs::write(&path, bytes).unwrap();
        let (app, view, session) = selection(root);
        let prepare = |id: &str, document: &str, len: u64| {
            prepare_selected(&view, id, document, path.to_str().unwrap(), "theme.css", Some(len), false)
        };
        let len = bytes.len() as u64;
        assert!(prepare(&session, "page", len).unwrap_err().starts_with("selected-file-read:"));
        app.fs_scope().allow_file(&path).unwrap();
        assert!(prepare(&session, "other", len).is_err());
        assert!(prepare(&session, "page", len + 1).unwrap_err().starts_with("selected-file-read:"));
        let wrong = begin_page_job(app.handle(), CasJobKind::CardOrModuleContentImport, Some("page".into())).unwrap();
        assert!(prepare(&wrong, "page", len).is_err());
        assert!(prepare_selected(&view, &session, "page", path.to_str().unwrap(), "theme.css", None, true).is_err());
        let hash = hex::encode(Sha256::digest(bytes));
        assert_eq!(PayloadCas::new(root).unwrap().stat_object(&hash).unwrap(), None);
        let accepted = prepare(&session, "page", len);
        assert!(accepted.is_ok(), "selected non-image with matching size");
        let accepted = serde_json::to_value(accepted.unwrap()).unwrap();
        assert_eq!(accepted.get("imageExt"), Some(&serde_json::Value::Null));
        assert_eq!(accepted["prepared"]["contentHash"], hash);
        let state = app.state::<DurableCasJobState>();
        for id in [&session, &wrong] {
            release_job(&mut state.jobs.lock().unwrap(), root, id, CasReleaseOutcome::Aborted).unwrap();
        }
        assert!(prepare(&session, "page", len).is_err());
        assert!(durable_cas_job_ids(root).unwrap().is_empty());
        assert!(fs::read_dir(root.join("assets/staging/uploads")).unwrap().next().is_none());
    }
}
