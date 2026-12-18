#[test]
fn source_observation_keeps_available_creation_time() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("Movie.mkv");
    std::fs::write(&path, b"movie").unwrap();
    let created = std::fs::metadata(&path)
        .unwrap()
        .created()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|duration| i64::try_from(duration.as_nanos()).ok());
    let observation = library::observe_source(&path).unwrap();
    assert_eq!(observation.created_ns, created);
    assert_eq!(observation.size_bytes, Some(5));
    assert!(observation.modified_ns.is_some());
}

#[test]
fn strm_observation_ignores_origin_and_whitespace_but_tracks_path_and_query() {
    use sha2::{Digest, Sha256};

    let tmp = tempfile::tempdir().unwrap();
    let strm = tmp.path().join("Episode.strm");

    let original = "http://127.0.0.1:8082/api/302?dname=115&driverId=1d4f4b76&fileid=3462217285014390231&spaceId=115\n";
    let migrated_origin = "  https://media.example.com/api/302?dname=115&driverId=1d4f4b76&fileid=3462217285014390231&spaceId=115\r\n";
    let with_userinfo_and_port = "https://user:pass@proxy.example.org:9443/api/302?dname=115&driverId=1d4f4b76&fileid=3462217285014390231&spaceId=115";
    let changed_query = "https://media.example.com/api/302?dname=115&driverId=1d4f4b76&fileid=9999999999999999999&spaceId=115";
    let changed_path = "https://media.example.com/api/v2/302?dname=115&driverId=1d4f4b76&fileid=3462217285014390231&spaceId=115";

    let expected_target =
        "/api/302?dname=115&driverId=1d4f4b76&fileid=3462217285014390231&spaceId=115";
    let expected_digest = format!("{:x}", Sha256::digest(expected_target.as_bytes()));
    let expected_version = format!("strm:{expected_digest}");

    std::fs::write(&strm, original).unwrap();
    let obs_original = library::observe_source(&strm).unwrap();
    assert_eq!(obs_original.source_version, expected_version);
    assert_eq!(
        obs_original.content_digest.as_deref(),
        Some(expected_digest.as_str())
    );

    for equivalent in [migrated_origin, with_userinfo_and_port] {
        std::fs::write(&strm, equivalent).unwrap();
        let obs = library::observe_source(&strm).unwrap();
        assert_eq!(
            obs.source_version, obs_original.source_version,
            "origin/port/scheme/whitespace change must preserve source_version"
        );
        assert_eq!(obs.content_digest, obs_original.content_digest);
        assert_eq!(
            library::current_source_version(&strm),
            obs_original.source_version
        );
    }

    for different in [changed_query, changed_path] {
        std::fs::write(&strm, different).unwrap();
        let obs = library::observe_source(&strm).unwrap();
        assert_ne!(
            obs.source_version, obs_original.source_version,
            "path or query change must advance source_version"
        );
        assert_ne!(obs.content_digest, obs_original.content_digest);
    }
}

#[test]
fn strm_observation_streams_exact_sha256_for_large_and_open_files() {
    use sha2::{Digest, Sha256};
    use std::io::Read;

    let tmp = tempfile::tempdir().unwrap();
    let strm = tmp.path().join("Movie.strm");
    // Exceeds the 64 KiB URL parsing window: falls back to streaming exact raw bytes.
    let payload = format!(
        "https://example.invalid/stream?pad={}\n",
        "x".repeat(70_000)
    );
    std::fs::write(&strm, payload.as_bytes()).unwrap();

    let mut hasher = Sha256::new();
    hasher.update(b"raw\0");
    hasher.update(payload.as_bytes());
    let expected_digest = format!("{:x}", hasher.finalize());
    let expected_version = format!("strm:{expected_digest}");

    let observed = library::observe_source(&strm).unwrap();
    assert_eq!(observed.source_version, expected_version);
    assert_eq!(
        observed.content_digest.as_deref(),
        Some(expected_digest.as_str())
    );
    assert_eq!(library::current_source_version(&strm), expected_version);

    let mut file = std::fs::File::open(&strm).unwrap();
    let mut prefix = [0u8; 16];
    file.read_exact(&mut prefix).unwrap();
    let metadata = file.metadata().unwrap();
    let open_observed = library::observe_open_source(&strm, &file, &metadata).unwrap();
    assert_eq!(open_observed.source_version, expected_version);
    assert_eq!(
        open_observed.content_digest.as_deref(),
        Some(expected_digest.as_str())
    );
}

#[test]
fn strm_identity_follows_the_url_selected_for_playback() {
    let tmp = tempfile::tempdir().unwrap();
    let strm = tmp.path().join("Episode.strm");
    let legacy_note = "https:legacy.invalid/keep";
    let a = "https://media.invalid/stream-a";
    let b = "https://media.invalid/stream-b";

    std::fs::write(&strm, format!("{legacy_note}\n{a}\n")).unwrap();
    assert_eq!(library::read_strm_url(&strm).as_deref(), Some(a));
    let original = library::current_source_version(&strm);

    std::fs::write(&strm, format!("{legacy_note}\n{b}\n")).unwrap();
    assert_eq!(library::read_strm_url(&strm).as_deref(), Some(b));
    assert_ne!(library::current_source_version(&strm), original);
}
