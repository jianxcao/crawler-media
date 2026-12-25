#[path = "test_submitter/mod.rs"]
mod test_submitter;

use std::fs;
use std::path::{Path, PathBuf};

use domain::{
    AtomRule, Coverage, FetchMode, Filter, FilterAtom, FilterId, Media, MediaId, MediaKind, SiteId,
    Subscribe, SubscribeId, Torrent, UserId,
};
use domain::{QualityFact, SubscribeFacts};
use library::{FileQuality, MediaProbe, TransferMode};
use subscribe::{RunInput, run, run_with_probe};
use test_submitter::TestMemoryDownloader as MemoryDownloader;

struct FixedProbe;

impl MediaProbe for FixedProbe {
    fn probe(&self, _path: &Path) -> Result<FileQuality, library::LibraryError> {
        Ok(FileQuality {
            resolution: Some("2160p".into()),
            codec: Some("hevc".into()),
            hdr: Some("hdr10".into()),
        })
    }
}

fn movie_filter() -> Filter {
    Filter {
        id: FilterId::new(),
        name: "movie".into(),
        atoms: vec![
            FilterAtom {
                priority: 100,
                rule: AtomRule::Resolution("2160p".into()),
                exclude: false,
            },
            FilterAtom {
                priority: 50,
                rule: AtomRule::Resolution("1080p".into()),
                exclude: false,
            },
            FilterAtom {
                priority: 20,
                rule: AtomRule::Source("BluRay".into()),
                exclude: false,
            },
        ],
        keep_old_versions: false,
    }
}

fn media_movie() -> Media {
    Media {
        id: MediaId::new(),
        kind: MediaKind::Movie,
        title: "The Matrix".into(),
        year: None,
        original_title: None,
        aliases: Vec::new(),
        tmdb_id: None,
        douban_id: None,
        tvdb_id: None,
        bangumi_id: None,
        anilist_id: None,
    }
}

fn media_tv() -> Media {
    Media {
        id: MediaId::new(),
        kind: MediaKind::Tv,
        title: "The Expanse".into(),
        year: None,
        original_title: None,
        aliases: Vec::new(),
        tmdb_id: None,
        douban_id: None,
        tvdb_id: None,
        bangumi_id: None,
        anilist_id: None,
    }
}

fn movie_sub(media: &Media, filter: &Filter, wash_cut: bool) -> Subscribe {
    Subscribe {
        id: SubscribeId::new(),
        user_id: UserId::new(),
        media_id: media.id,
        coverage: Coverage::Movie,
        fetch_mode: FetchMode::Search,
        filter_id: filter.id,
        wash_cut,
        keep_old_versions: false,
        wash_cut_filter_id: None,
        full_season_pack: false,
        downloader_id: None,
        library_id: None,
        tracking_state: "active".into(),
        follow_future: false,
        search_interval_secs: 1800,
    }
}

fn tv_sub(media: &Media, filter: &Filter, wash_cut: bool, pack: bool) -> Subscribe {
    Subscribe {
        id: SubscribeId::new(),
        user_id: UserId::new(),
        media_id: media.id,
        coverage: Coverage::Tv {
            season: 1,
            episode_from: 1,
            episode_to: Some(3),
        },
        fetch_mode: FetchMode::Search,
        filter_id: filter.id,
        wash_cut,
        keep_old_versions: false,
        wash_cut_filter_id: None,
        full_season_pack: pack,
        downloader_id: None,
        library_id: None,
        tracking_state: "active".into(),
        follow_future: false,
        search_interval_secs: 1800,
    }
}

fn torrent(title: &str, enclosure: &str) -> Torrent {
    Torrent {
        site_id: SiteId::new(),
        title: title.into(),
        enclosure: enclosure.into(),
        size_bytes: Some(1_000),
        seeders: Some(5),
        free: true,
        hr: Some(false),
        imdb_id: None,
        id: None,
        leechers: None,
        snatched: None,
        upload_time: None,
        detail_url: None,
        category: None,
        poster_url: None,
        free_2x: false,
        free_until: None,
    }
}

fn write_probed(path: &Path, resolution: &str, codec: &str, hdr: &str) {
    fs::write(
        path,
        format!(r#"{{"resolution":"{resolution}","codec":"{codec}","hdr":"{hdr}"}}"#),
    )
    .unwrap();
}

fn map_file(dl: &MemoryDownloader, torrent: &Torrent, src: PathBuf) {
    dl.map_enclosure(&torrent.enclosure, src);
}

mod admission {
    use super::*;

    #[test]
    fn movie_fill_completes_after_one_acceptable_torrent() {
        let tmp = tempfile::tempdir().unwrap();
        let media = media_movie();
        let filter = movie_filter();
        let sub = movie_sub(&media, &filter, false);
        let t = torrent(
            "The.Matrix.1999.2160p.BluRay.x265-GROUP",
            "https://pt.example/dl/1",
        );
        let src = tmp.path().join("src.mkv");
        write_probed(&src, "2160p", "hevc", "hdr10");
        let dl = MemoryDownloader::new(tmp.path().join("stage"));
        map_file(&dl, &t, src);

        let outcome = run(run_input(
            &sub,
            &media,
            &filter,
            vec![t.clone()],
            SubscribeFacts::default(),
            &dl,
            &tmp.path().join("lib"),
        ))
        .unwrap();

        assert!(outcome.completed);
        assert_eq!(dl.added().len(), 1);
        assert_eq!(outcome.files.len(), 1);
        assert_eq!(outcome.files[0].file.media_id, media.id);
        assert_eq!(outcome.facts.movie().unwrap().score, 100);
    }

    #[test]
    fn tv_fill_does_not_send_already_owned_episodes() {
        let tmp = tempfile::tempdir().unwrap();
        let media = media_tv();
        let filter = movie_filter();
        let sub = tv_sub(&media, &filter, false, false);
        let e1 = torrent(
            "The.Expanse.S01E01.1080p.BluRay.x264",
            "https://pt.example/dl/e1",
        );
        let e2 = torrent(
            "The.Expanse.S01E02.1080p.BluRay.x264",
            "https://pt.example/dl/e2",
        );
        let src = tmp.path().join("e2.mkv");
        write_probed(&src, "1080p", "h264", "");
        let dl = MemoryDownloader::new(tmp.path().join("stage"));
        map_file(&dl, &e2, src);

        let mut facts = SubscribeFacts::default();
        facts.upsert(
            Some(1),
            Some(1),
            QualityFact {
                score: 50,
                path: Some("/already/e1.mkv".into()),
            },
        );

        let outcome = run(run_input(
            &sub,
            &media,
            &filter,
            vec![e1, e2.clone()],
            facts,
            &dl,
            &tmp.path().join("lib"),
        ))
        .unwrap();

        let added = dl.added();
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].enclosure, e2.enclosure);
        assert!(outcome.facts.get(Some(1), Some(1)).is_some());
        assert!(outcome.facts.get(Some(1), Some(2)).is_some());
        assert!(!outcome.completed);
    }
    #[test]
    fn quality_match_does_not_download_the_wrong_media() {
        let tmp = tempfile::tempdir().unwrap();
        let media = media_movie();
        let filter = movie_filter();
        let sub = movie_sub(&media, &filter, false);
        let wrong = torrent(
            "Dune.Part.Two.2024.2160p.BluRay.x265-GROUP",
            "https://pt.example/dl/dune",
        );
        let source = tmp.path().join("dune.mkv");
        fs::write(&source, b"fixture").unwrap();
        let dl = MemoryDownloader::new(tmp.path().join("stage"));
        map_file(&dl, &wrong, source);

        let outcome = run(run_input(
            &sub,
            &media,
            &filter,
            vec![wrong],
            SubscribeFacts::default(),
            &dl,
            &tmp.path().join("lib"),
        ))
        .unwrap();

        assert!(dl.added().is_empty());
        assert!(outcome.files.is_empty());
        assert!(!outcome.completed);
    }

    #[test]
    fn admit_and_add_does_not_wait_for_downloader_files() {
        let tmp = tempfile::tempdir().unwrap();
        let media = media_movie();
        let filter = movie_filter();
        let sub = movie_sub(&media, &filter, false);
        let t = torrent(
            "The.Matrix.1999.2160p.BluRay.x265-GROUP",
            "https://pt.example/dl/later",
        );
        let src = tmp.path().join("later.mkv");
        write_probed(&src, "2160p", "hevc", "hdr10");
        let dl = MemoryDownloader::new(tmp.path().join("stage"));
        let library_root = tmp.path().join("lib");

        let added = subscribe::admit_and_add(run_input(
            &sub,
            &media,
            &filter,
            vec![t.clone()],
            SubscribeFacts::default(),
            &dl,
            &library_root,
        ))
        .unwrap();
        assert_eq!(dl.added().len(), 1);
        assert_eq!(added.chosen.len(), 1);
        assert!(added.outcome.files.is_empty());
        assert!(!added.outcome.completed);

        map_file(&dl, &t, src);
        let outcome = subscribe::collect_completed(added, &FixedProbe).unwrap();
        assert_eq!(outcome.files.len(), 1);
        assert!(outcome.completed);
    }
}
mod season_pack {
    use super::*;

    #[test]
    fn full_season_pack_is_a_flag_on_the_same_subscribe() {
        let tmp = tempfile::tempdir().unwrap();
        let media = media_tv();
        let filter = movie_filter();
        let sub = tv_sub(&media, &filter, false, true);
        let single = torrent(
            "The.Expanse.S01E01.1080p.BluRay.x264",
            "https://pt.example/dl/e1",
        );
        let pack = torrent(
            "The.Expanse.S01E01-E03.1080p.BluRay.x264",
            "https://pt.example/dl/pack",
        );
        let src = tmp.path().join("pack.mkv");
        write_probed(&src, "1080p", "h264", "");
        let dl = MemoryDownloader::new(tmp.path().join("stage"));
        map_file(&dl, &pack, src);

        let outcome = run(run_input(
            &sub,
            &media,
            &filter,
            vec![single, pack.clone()],
            SubscribeFacts::default(),
            &dl,
            &tmp.path().join("lib"),
        ))
        .unwrap();

        assert_eq!(dl.added().len(), 1);
        assert_eq!(dl.added()[0].enclosure, pack.enclosure);
        assert!(outcome.facts.get(Some(1), Some(1)).is_some());
        assert!(outcome.facts.get(Some(1), Some(2)).is_some());
        assert!(outcome.facts.get(Some(1), Some(3)).is_some());
        assert!(outcome.completed);
    }
    #[test]
    fn full_season_pack_transfers_each_episode_file_to_its_own_ledger_slot() {
        let tmp = tempfile::tempdir().unwrap();
        let media = media_tv();
        let filter = movie_filter();
        let sub = tv_sub(&media, &filter, false, true);
        let pack = torrent(
            "The.Expanse.S01E01-E03.1080p.BluRay.x264",
            "https://pt.example/dl/pack-files",
        );
        let files: Vec<PathBuf> = (1..=3)
            .map(|episode| {
                let path = tmp.path().join(format!(
                    "The.Expanse.S01E{episode:02}.1080p.BluRay.x264.mkv"
                ));
                fs::write(&path, b"fixture").unwrap();
                path
            })
            .collect();
        let dl = MemoryDownloader::new(tmp.path().join("stage"));
        dl.map_enclosure_files(&pack.enclosure, files);

        let outcome = run(run_input(
            &sub,
            &media,
            &filter,
            vec![pack],
            SubscribeFacts::default(),
            &dl,
            &tmp.path().join("lib"),
        ))
        .unwrap();

        assert_eq!(outcome.files.len(), 3);
        let mut episodes: Vec<i32> = outcome
            .files
            .iter()
            .flat_map(|coverage| coverage.units.iter().map(|unit| unit.episode))
            .collect();
        episodes.sort_unstable();
        assert_eq!(episodes, vec![1, 2, 3]);
        assert!(outcome.completed);
    }

    #[test]
    fn single_file_season_pack_populates_covered_units_for_window() {
        let tmp = tempfile::tempdir().unwrap();
        let media = media_tv();
        let filter = movie_filter();

        // Window 5..=8 with single-file season compilation `Show.S01.1080p.mkv`.
        let mut sub_5_8 = tv_sub(&media, &filter, false, true);
        sub_5_8.coverage = Coverage::Tv {
            season: 1,
            episode_from: 5,
            episode_to: Some(8),
        };
        let pack = torrent(
            "The.Expanse.S01.1080p.BluRay.x264",
            "https://pt.example/dl/s01-single-5-8",
        );
        let src = tmp.path().join("The.Expanse.S01.1080p.mkv");
        write_probed(&src, "1080p", "h264", "");
        let dl = MemoryDownloader::new(tmp.path().join("stage-5-8"));
        map_file(&dl, &pack, src);
        let outcome = run(run_input(
            &sub_5_8,
            &media,
            &filter,
            vec![pack],
            SubscribeFacts::default(),
            &dl,
            &tmp.path().join("lib-5-8"),
        ))
        .unwrap();
        assert_eq!(outcome.files.len(), 1);
        assert_eq!(
            outcome.files[0].units,
            vec![
                domain::UnitKey::new(1, 5),
                domain::UnitKey::new(1, 6),
                domain::UnitKey::new(1, 7),
                domain::UnitKey::new(1, 8),
            ]
        );
        assert!(outcome.completed);

        // Window 1..=4 with single-file season compilation `Show.S01.1080p.mkv`.
        let mut sub_1_4 = tv_sub(&media, &filter, false, true);
        sub_1_4.coverage = Coverage::Tv {
            season: 1,
            episode_from: 1,
            episode_to: Some(4),
        };
        let pack_1_4 = torrent(
            "The.Expanse.S01.1080p.BluRay.x264",
            "https://pt.example/dl/s01-single-1-4",
        );
        let src_1_4 = tmp.path().join("The.Expanse.S01.1080p.1-4.mkv");
        write_probed(&src_1_4, "1080p", "h264", "");
        let dl_1_4 = MemoryDownloader::new(tmp.path().join("stage-1-4"));
        map_file(&dl_1_4, &pack_1_4, src_1_4);
        let outcome_1_4 = run(run_input(
            &sub_1_4,
            &media,
            &filter,
            vec![pack_1_4],
            SubscribeFacts::default(),
            &dl_1_4,
            &tmp.path().join("lib-1-4"),
        ))
        .unwrap();
        assert_eq!(outcome_1_4.files.len(), 1);
        assert_eq!(
            outcome_1_4.files[0].units,
            vec![
                domain::UnitKey::new(1, 1),
                domain::UnitKey::new(1, 2),
                domain::UnitKey::new(1, 3),
                domain::UnitKey::new(1, 4),
            ]
        );
        assert!(outcome_1_4.completed);

        // Multi-episode file `S01E01-E02` continues using `episode_span()`.
        let sub_multi = tv_sub(&media, &filter, false, false);
        let multi = torrent(
            "The.Expanse.S01E01-E02.1080p.BluRay.x264",
            "https://pt.example/dl/multi-1-2",
        );
        let src_multi = tmp.path().join("The.Expanse.S01E01-E02.1080p.mkv");
        write_probed(&src_multi, "1080p", "h264", "");
        let dl_multi = MemoryDownloader::new(tmp.path().join("stage-multi"));
        map_file(&dl_multi, &multi, src_multi);
        let outcome_multi = run(run_input(
            &sub_multi,
            &media,
            &filter,
            vec![multi],
            SubscribeFacts::default(),
            &dl_multi,
            &tmp.path().join("lib-multi"),
        ))
        .unwrap();
        assert_eq!(outcome_multi.files.len(), 1);
        assert_eq!(
            outcome_multi.files[0].units,
            vec![domain::UnitKey::new(1, 1), domain::UnitKey::new(1, 2)]
        );
    }
}
mod transfer {
    use super::*;

    struct ReservationRecorder(std::cell::RefCell<Option<domain::FileCoverage>>);

    impl subscribe::TransferRecorder for ReservationRecorder {
        fn prepare(
            &self,
            candidate: &domain::FileCoverage,
            _: &Path,
            _: TransferMode,
        ) -> Result<domain::FileCoverage, subscribe::SubscribeError> {
            assert!(
                !candidate.file.path.exists(),
                "reservation must precede publication"
            );
            *self.0.borrow_mut() = Some(candidate.clone());
            Ok(candidate.clone())
        }

        fn published(
            &self,
            candidate: &domain::FileCoverage,
        ) -> Result<(), subscribe::SubscribeError> {
            assert!(candidate.file.path.is_file());
            assert_eq!(
                self.0.borrow().as_ref().unwrap().file.file_id,
                candidate.file.file_id
            );
            Ok(())
        }
    }

    #[test]
    fn recorded_collection_reserves_intended_path_before_publication() {
        let tmp = tempfile::tempdir().unwrap();
        let media = media_movie();
        let filter = movie_filter();
        let sub = movie_sub(&media, &filter, false);
        let torrent = torrent(
            "The.Matrix.1999.1080p.BluRay.x264-GROUP",
            "https://pt.example/recorded",
        );
        let source = tmp.path().join("The.Matrix.1999.1080p.mkv");
        fs::write(&source, b"video").unwrap();
        let dl = MemoryDownloader::new(tmp.path().join("stage"));
        map_file(&dl, &torrent, source);
        let root = tmp.path().join("lib");
        let added = subscribe::admit_and_add(run_input(
            &sub,
            &media,
            &filter,
            vec![torrent],
            SubscribeFacts::default(),
            &dl,
            &root,
        ))
        .unwrap();
        let recorder = ReservationRecorder(Default::default());
        let outcome = subscribe::collect_completed_recorded(
            added,
            &FixedProbe,
            &[],
            &library::WorkControl::default(),
            Some(&recorder),
        )
        .unwrap();
        assert_eq!(outcome.files.len(), 1);
        assert_eq!(
            outcome.files[0].file.path,
            recorder.0.borrow().as_ref().unwrap().file.path
        );
        assert!(outcome.collection_errors.is_empty());
    }

    #[test]
    fn pending_publication_retry_reuses_reserved_destination() {
        let tmp = tempfile::tempdir().unwrap();
        let media = media_movie();
        let filter = movie_filter();
        let sub = movie_sub(&media, &filter, false);
        let torrent = torrent(
            "The.Matrix.1999.1080p.BluRay.x264-GROUP",
            "https://pt.example/pending",
        );
        let source = tmp.path().join("The.Matrix.1999.1080p.mkv");
        fs::write(&source, b"video").unwrap();
        let dl = MemoryDownloader::new(tmp.path().join("stage"));
        map_file(&dl, &torrent, source.clone());
        let root = tmp.path().join("lib");
        let destination = root.join("reserved.mkv");
        let mut mapping = subscribe::collection_destinations::DestinationMapping::new(
            tmp.path()
                .join("stage")
                .join(source.file_name().unwrap())
                .display()
                .to_string(),
            &destination,
        );
        mapping.transfer_pending = true;
        let added = subscribe::admit_and_add(run_input(
            &sub,
            &media,
            &filter,
            vec![torrent],
            SubscribeFacts::default(),
            &dl,
            &root,
        ))
        .unwrap();
        let recorder = ReservationRecorder(Default::default());
        let outcome = subscribe::collect_completed_recorded(
            added,
            &FixedProbe,
            &[mapping],
            &library::WorkControl::default(),
            Some(&recorder),
        )
        .unwrap();
        assert!(outcome.collection_errors.is_empty());
        assert_eq!(outcome.files.len(), 1);
        assert_eq!(outcome.files[0].file.path, destination);
        assert_eq!(fs::read_dir(root).unwrap().count(), 1);
    }

    #[test]
    fn transfer_ledger_row_uses_probed_quality() {
        let tmp = tempfile::tempdir().unwrap();
        let media = media_movie();
        let filter = movie_filter();
        let sub = movie_sub(&media, &filter, false);
        let t = torrent(
            "The.Matrix.1999.1080p.BluRay.x264-GROUP",
            "https://pt.example/dl/1",
        );
        let src = tmp.path().join("probed.mkv");
        write_probed(&src, "2160p", "hevc", "hdr10");
        let dl = MemoryDownloader::new(tmp.path().join("stage"));
        map_file(&dl, &t, src);

        let outcome = run_with_probe(
            run_input(
                &sub,
                &media,
                &filter,
                vec![t],
                SubscribeFacts::default(),
                &dl,
                &tmp.path().join("lib"),
            ),
            &FixedProbe,
        )
        .unwrap();

        let coverage = &outcome.files[0];
        let file = &coverage.file;
        assert_eq!(file.media_id, media.id);
        assert!(file.path.exists());
        assert_eq!(file.resolution.as_deref(), Some("2160p"));
        assert_eq!(file.codec.as_deref(), Some("hevc"));
        assert_eq!(file.hdr.as_deref(), Some("hdr10"));
        assert_eq!(file.quality_source, domain::QualitySource::Probe);
        assert_eq!(coverage.units, vec![domain::UnitKey::WHOLE]);
    }

    #[test]
    fn transfer_falls_back_to_release_when_probe_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let media = media_movie();
        let filter = movie_filter();
        let sub = movie_sub(&media, &filter, false);
        let t = torrent(
            "The.Matrix.1999.1080p.BluRay.x264-GROUP",
            "https://pt.example/dl/1",
        );
        let src = tmp.path().join("opaque.mkv");
        fs::write(&src, b"\x00\x01not-json").unwrap();
        let dl = MemoryDownloader::new(tmp.path().join("stage"));
        map_file(&dl, &t, src);

        let outcome = run(run_input(
            &sub,
            &media,
            &filter,
            vec![t],
            SubscribeFacts::default(),
            &dl,
            &tmp.path().join("lib"),
        ))
        .unwrap();

        let file = &outcome.files[0].file;
        assert_eq!(file.resolution.as_deref(), Some("1080p"));
        assert_eq!(file.quality_source, domain::QualitySource::Release);
        assert_eq!(file.confidence, domain::Confidence::Low);
    }
    #[test]
    fn extra_files_do_not_overwrite_the_main_library_file() {
        let tmp = tempfile::tempdir().unwrap();
        let media = media_movie();
        let filter = movie_filter();
        let sub = movie_sub(&media, &filter, false);
        let t = torrent(
            "The.Matrix.1999.2160p.BluRay.x265-GROUP",
            "https://pt.example/dl/extras",
        );
        let feature = tmp
            .path()
            .join("The.Matrix.1999.2160p.BluRay.x265-GROUP.mkv");
        let sample = tmp.path().join("sample.mkv");
        fs::write(&feature, b"feature").unwrap();
        fs::write(&sample, b"sample").unwrap();
        let dl = MemoryDownloader::new(tmp.path().join("stage"));
        dl.map_enclosure_files(&t.enclosure, vec![feature, sample]);

        let outcome = run(run_input(
            &sub,
            &media,
            &filter,
            vec![t],
            SubscribeFacts::default(),
            &dl,
            &tmp.path().join("lib"),
        ))
        .unwrap();

        assert_eq!(outcome.files.len(), 2);
        let mut names: Vec<_> = outcome
            .files
            .iter()
            .map(|coverage| {
                coverage
                    .file
                    .path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        assert_eq!(names.len(), 2);
        assert_ne!(names[0], names[1]);
        for name in &names {
            assert!(name.ends_with(".mkv"));
            assert!(!name.contains("BluRay"));
        }
        for coverage in &outcome.files {
            assert!(coverage.file.path.is_file());
        }
        assert_ne!(
            fs::read(&outcome.files[0].file.path).unwrap(),
            fs::read(&outcome.files[1].file.path).unwrap()
        );
    }

    #[test]
    fn renamed_destination_outside_library_root_or_via_symlink_falls_back_to_default_dest() {
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        let root = tmp.path().join("lib");
        fs::create_dir_all(&root).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, root.join("escape_link")).unwrap();

        let media = media_movie();
        let filter = movie_filter();
        let sub = movie_sub(&media, &filter, false);

        for (idx, bad_dest) in [
            outside.join("escaped1.mkv"),
            root.clone(),
            #[cfg(unix)]
            root.join("escape_link/escaped2.mkv"),
        ]
        .into_iter()
        .enumerate()
        {
            let sub_root = root.join(format!("case-{idx}"));
            fs::create_dir_all(&sub_root).unwrap();
            #[cfg(unix)]
            std::os::unix::fs::symlink(&outside, sub_root.join("escape_link")).unwrap();
            let target_dest = if bad_dest == root {
                sub_root.clone()
            } else if bad_dest.ends_with("escaped2.mkv") {
                sub_root.join("escape_link/escaped2.mkv")
            } else {
                bad_dest
            };

            let t = torrent(
                "The.Matrix.1999.1080p.BluRay.x264-GROUP",
                &format!("https://pt.example/rename-bad-{idx}"),
            );
            let src_name = format!("The.Matrix.1999.1080p.{idx}.mkv");
            let src = tmp.path().join(&src_name);
            fs::write(&src, b"video").unwrap();
            let stage = tmp.path().join(format!("stage-{idx}"));
            let dl = MemoryDownloader::new(&stage);
            map_file(&dl, &t, src);

            let mut input = run_input(
                &sub,
                &media,
                &filter,
                vec![t],
                SubscribeFacts::default(),
                &dl,
                &sub_root,
            );
            input
                .renamed_destinations
                .insert(stage.join(&src_name), target_dest);
            let outcome = run_with_probe(input, &FixedProbe).unwrap();
            assert_eq!(outcome.files.len(), 1, "case {idx} must fall back cleanly");
            assert!(outcome.files[0].file.path.starts_with(&sub_root));
            assert!(fs::read_dir(&outside).unwrap().next().is_none());
        }

        // Valid renamed destination inside a not-yet-existing library_root still succeeds.
        let fresh_root = tmp.path().join("fresh/nested/lib");
        let t_ok = torrent(
            "The.Matrix.1999.1080p.BluRay.x264-GROUP",
            "https://pt.example/rename-ok",
        );
        let src_ok = tmp.path().join("The.Matrix.1999.1080p.ok.mkv");
        fs::write(&src_ok, b"video").unwrap();
        let stage_ok = tmp.path().join("stage-ok");
        let dl_ok = MemoryDownloader::new(&stage_ok);
        map_file(&dl_ok, &t_ok, src_ok);
        let custom_dest = fresh_root.join("Custom/Matrix-Renamed.mkv");
        let mut input_ok = run_input(
            &sub,
            &media,
            &filter,
            vec![t_ok],
            SubscribeFacts::default(),
            &dl_ok,
            &fresh_root,
        );
        input_ok.renamed_destinations.insert(
            stage_ok.join("The.Matrix.1999.1080p.ok.mkv"),
            custom_dest.clone(),
        );
        let outcome_ok = run_with_probe(input_ok, &FixedProbe).unwrap();
        assert_eq!(outcome_ok.files.len(), 1);
        assert_eq!(outcome_ok.files[0].file.path, custom_dest);
    }

    #[test]
    fn pending_reservation_via_symlink_or_equal_to_root_is_rejected_by_reserve_and_publish() {
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let outside = tmp.path().join("outside");
        let root = tmp.path().join("lib");
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&root).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, root.join("escape_link")).unwrap();

        let media = media_movie();
        let filter = movie_filter();
        let sub = movie_sub(&media, &filter, false);

        for (idx, bad_dest) in [
            root.clone(),
            #[cfg(unix)]
            root.join("escape_link/escaped.mkv"),
        ]
        .into_iter()
        .enumerate()
        {
            let t = torrent(
                "The.Matrix.1999.1080p.BluRay.x264-GROUP",
                &format!("https://pt.example/pending-bad-{idx}"),
            );
            let src_name = format!("The.Matrix.1999.1080p.p{idx}.mkv");
            let src = tmp.path().join(&src_name);
            fs::write(&src, b"video").unwrap();
            let stage = tmp.path().join(format!("pstage-{idx}"));
            let dl = MemoryDownloader::new(&stage);
            map_file(&dl, &t, src);

            let mut mapping = subscribe::collection_destinations::DestinationMapping::new(
                stage.join(&src_name).display().to_string(),
                &bad_dest,
            );
            mapping.transfer_pending = true;
            let added = subscribe::admit_and_add(run_input(
                &sub,
                &media,
                &filter,
                vec![t],
                SubscribeFacts::default(),
                &dl,
                &root,
            ))
            .unwrap();
            let outcome = subscribe::collect_completed_recorded(
                added,
                &FixedProbe,
                &[mapping],
                &library::WorkControl::default(),
                None,
            )
            .unwrap();
            assert!(outcome.files.is_empty(), "case {idx} must be rejected");
            assert!(!outcome.collection_errors.is_empty());
            assert!(fs::read_dir(&outside).unwrap().next().is_none());
        }
    }
}
mod wash_cut {
    use super::*;

    #[test]
    fn wash_cut_replaces_only_when_score_strictly_greater() {
        let tmp = tempfile::tempdir().unwrap();
        let media = media_movie();
        let filter = movie_filter();
        let sub = movie_sub(&media, &filter, true);
        let old_lib = tmp.path().join("lib/old.mkv");
        fs::create_dir_all(old_lib.parent().unwrap()).unwrap();
        write_probed(&old_lib, "1080p", "h264", "");
        let mut facts = SubscribeFacts::default();
        facts.upsert(
            None,
            None,
            QualityFact {
                score: 50,
                path: Some(old_lib.display().to_string()),
            },
        );
        facts.set_quality(
            old_lib.display().to_string(),
            release::parse("The.Matrix.1999.1080p.BluRay.x264"),
        );

        let worse = torrent(
            "The.Matrix.1999.1080p.BluRay.x264-OLD",
            "https://pt.example/dl/worse",
        );
        let better = torrent(
            "The.Matrix.1999.2160p.BluRay.x265-NEW",
            "https://pt.example/dl/better",
        );
        let src = tmp.path().join("better.mkv");
        write_probed(&src, "2160p", "hevc", "hdr10");
        let dl = MemoryDownloader::new(tmp.path().join("stage"));
        map_file(&dl, &worse, tmp.path().join("missing-worse"));
        map_file(&dl, &better, src);

        let outcome = subscribe::run_with_probe(
            run_input(
                &sub,
                &media,
                &filter,
                vec![worse, better],
                facts,
                &dl,
                &tmp.path().join("lib"),
            ),
            &FileProbe,
        )
        .unwrap();

        assert_eq!(dl.added().len(), 1);
        assert_eq!(dl.added()[0].title, "The.Matrix.1999.2160p.BluRay.x265-NEW");
        assert_eq!(outcome.facts.movie().unwrap().score, 100);
        assert!(!old_lib.exists());
        let seed = tmp.path().join("stage");
        assert!(seed.exists());
    }

    struct FileProbe;

    fn tagged(text: &str, key: &str) -> Option<String> {
        let needle = format!("\"{key}\":\"");
        let start = text.find(&needle)? + needle.len();
        let rest = text.get(start..)?;
        let end = rest.find('"')?;
        let value = &rest[..end];
        (!value.is_empty()).then(|| value.to_string())
    }

    impl library::MediaProbe for FileProbe {
        fn probe(
            &self,
            path: &std::path::Path,
        ) -> Result<library::FileQuality, library::LibraryError> {
            let text = fs::read_to_string(path).map_err(library::LibraryError::Io)?;
            Ok(library::FileQuality {
                resolution: tagged(&text, "resolution"),
                codec: tagged(&text, "codec"),
                hdr: tagged(&text, "hdr"),
            })
        }
    }

    #[test]
    fn probed_lower_quality_does_not_delete_the_owned_file() {
        assert_rejected_probe_preserves_owned(50, "720p", "h264");
    }

    #[test]
    fn probed_lower_quality_cannot_delete_a_low_scoring_owned_file() {
        assert_rejected_probe_preserves_owned(10, "720p", "h264");
    }

    #[test]
    fn probed_codec_downgrade_cannot_use_the_title_score_to_replace() {
        assert_rejected_probe_preserves_owned(10, "1080p", "mpeg2video");
    }

    fn assert_rejected_probe_preserves_owned(old_score: i32, resolution: &str, codec: &str) {
        let tmp = tempfile::tempdir().unwrap();
        let media = media_movie();
        let filter = movie_filter();
        let sub = movie_sub(&media, &filter, true);
        let old_lib = tmp.path().join("lib/old.mkv");
        fs::create_dir_all(old_lib.parent().unwrap()).unwrap();
        write_probed(&old_lib, "1080p", "h264", "");
        let mut facts = SubscribeFacts::default();
        facts.upsert(
            None,
            None,
            QualityFact {
                score: old_score,
                path: Some(old_lib.display().to_string()),
            },
        );
        facts.set_quality(
            old_lib.display().to_string(),
            release::parse("The.Matrix.1999.1080p.BluRay.x264"),
        );
        let labeled_better = torrent(
            "The.Matrix.1999.2160p.BluRay.x265-FAKE",
            "https://pt.example/dl/fake",
        );
        let src = tmp.path().join("fake.mkv");
        write_probed(&src, resolution, codec, "");
        let dl = MemoryDownloader::new(tmp.path().join("stage"));
        map_file(&dl, &labeled_better, src);
        let library = tmp.path().join("lib");
        let mut input = run_input(
            &sub,
            &media,
            &filter,
            vec![labeled_better],
            facts,
            &dl,
            &library,
        );
        input.wash_filter = Some(&filter);

        let outcome = subscribe::run_with_probe(input, &FileProbe).unwrap();

        assert_eq!(
            outcome.facts.movie().unwrap().path.as_deref(),
            old_lib.to_str()
        );
        assert_eq!(outcome.facts.movie().unwrap().score, old_score);
        // Review N-1: a non-upgrade is probed at the source and never published.
        assert!(
            outcome.files.is_empty(),
            "rejected alternate is not recorded"
        );
        assert!(
            outcome.removed_paths.is_empty(),
            "{:?}",
            outcome.removed_paths
        );
        assert_eq!(outcome.rejected_enclosures.len(), 1);
        assert!(
            old_lib.exists(),
            "标称更高、probe 更低的新文件不能删除在位版本"
        );
        assert!(
            !outcome
                .removed_paths
                .iter()
                .any(|path| path == &old_lib.display().to_string()),
            "旧文件不能进入删除清单: {:?}",
            outcome.removed_paths
        );
    }

    #[test]
    fn unknown_quality_keeps_old_file_and_never_submits_replacement() {
        let tmp = tempfile::tempdir().unwrap();
        let media = media_movie();
        let filter = movie_filter();
        let sub = movie_sub(&media, &filter, true);
        let old = tmp.path().join("lib/unknown.mkv");
        fs::create_dir_all(old.parent().unwrap()).unwrap();
        fs::write(&old, b"owned bytes").unwrap();
        let mut facts = SubscribeFacts::default();
        facts.replace(
            None,
            None,
            QualityFact {
                score: 0,
                path: Some(old.display().to_string()),
            },
        );
        let candidate = torrent(
            "The.Matrix.1999.2160p.BluRay.x265",
            "https://pt.example/new",
        );
        let dl = MemoryDownloader::new(tmp.path().join("stage"));
        let outcome = run(run_input(
            &sub,
            &media,
            &filter,
            vec![candidate],
            facts,
            &dl,
            &tmp.path().join("lib"),
        ))
        .unwrap();
        assert!(dl.added().is_empty());
        assert_eq!(fs::read(&old).unwrap(), b"owned bytes");
        assert!(outcome.removed_paths.is_empty());
        assert_eq!(outcome.facts.movie().unwrap().path.as_deref(), old.to_str());
    }

    #[test]
    fn wash_cut_preserve_removed_keeps_old_file() {
        let tmp = tempfile::tempdir().unwrap();
        let media = media_movie();
        let filter = movie_filter();
        let sub = movie_sub(&media, &filter, true);
        let old_lib = tmp.path().join("lib/old.mkv");
        fs::create_dir_all(old_lib.parent().unwrap()).unwrap();
        write_probed(&old_lib, "1080p", "h264", "");
        let mut facts = SubscribeFacts::default();
        facts.upsert(
            None,
            None,
            QualityFact {
                score: 50,
                path: Some(old_lib.display().to_string()),
            },
        );
        facts.set_quality(
            old_lib.display().to_string(),
            release::parse("The.Matrix.1999.1080p.BluRay.x264"),
        );
        let better = torrent(
            "The.Matrix.1999.2160p.BluRay.x265-NEW",
            "https://pt.example/dl/better",
        );
        let src = tmp.path().join("better.mkv");
        write_probed(&src, "2160p", "hevc", "hdr10");
        let dl = MemoryDownloader::new(tmp.path().join("stage"));
        map_file(&dl, &better, src);

        let outcome = subscribe::run_with_probe(
            RunInput {
                preserve_removed: true,
                ..run_input(
                    &sub,
                    &media,
                    &filter,
                    vec![better],
                    facts,
                    &dl,
                    &tmp.path().join("lib"),
                )
            },
            &FileProbe,
        )
        .unwrap();

        assert_eq!(outcome.removed_paths, vec![old_lib.display().to_string()]);
        assert!(old_lib.exists(), "preserve_removed keeps the replaced file");
    }

    #[test]
    fn wash_cut_never_decreases_recorded_score() {
        let tmp = tempfile::tempdir().unwrap();
        let media = media_movie();
        let filter = movie_filter();
        let sub = movie_sub(&media, &filter, true);
        let mut facts = SubscribeFacts::default();
        facts.upsert(
            None,
            None,
            QualityFact {
                score: 100,
                path: Some("/lib/uhd.mkv".into()),
            },
        );
        let worse = torrent(
            "The.Matrix.1999.1080p.BluRay.x264-OLD",
            "https://pt.example/dl/worse",
        );
        let dl = MemoryDownloader::new(tmp.path().join("stage"));

        let outcome = run(run_input(
            &sub,
            &media,
            &filter,
            vec![worse],
            facts,
            &dl,
            &tmp.path().join("lib"),
        ))
        .unwrap();

        assert!(dl.added().is_empty());
        assert_eq!(outcome.facts.movie().unwrap().score, 100);
    }
    #[test]
    fn wash_cut_remains_active_after_owning_a_movie() {
        let tmp = tempfile::tempdir().unwrap();
        let media = media_movie();
        let filter = movie_filter();
        let sub = movie_sub(&media, &filter, true);
        let mut facts = SubscribeFacts::default();
        facts.upsert(
            None,
            None,
            QualityFact {
                score: 100,
                path: Some("/lib/movie.mkv".into()),
            },
        );
        let dl = MemoryDownloader::new(tmp.path().join("stage"));

        let outcome = run(run_input(
            &sub,
            &media,
            &filter,
            Vec::new(),
            facts,
            &dl,
            &tmp.path().join("lib"),
        ))
        .unwrap();

        assert!(!outcome.completed);
    }

    #[test]
    fn wash_cut_keep_old_versions_keeps_both_files() {
        let tmp = tempfile::tempdir().unwrap();
        let media = media_movie();
        let filter = movie_filter();
        let mut sub = movie_sub(&media, &filter, true);
        sub.keep_old_versions = true;
        let old_lib = tmp.path().join("lib/old.mkv");
        fs::create_dir_all(old_lib.parent().unwrap()).unwrap();
        write_probed(&old_lib, "1080p", "h264", "");
        let mut facts = SubscribeFacts::default();
        facts.upsert(
            None,
            None,
            QualityFact {
                score: 50,
                path: Some(old_lib.display().to_string()),
            },
        );
        facts.set_quality(
            old_lib.display().to_string(),
            release::parse("The.Matrix.1999.1080p.BluRay.x264"),
        );
        let better = torrent(
            "The.Matrix.1999.2160p.BluRay.x265-NEW",
            "https://pt.example/dl/better2",
        );
        let src = tmp.path().join("better2.mkv");
        write_probed(&src, "2160p", "hevc", "hdr10");
        let dl = MemoryDownloader::new(tmp.path().join("stage"));
        map_file(&dl, &better, src);

        let outcome = subscribe::run_with_probe(
            run_input(
                &sub,
                &media,
                &filter,
                vec![better],
                facts,
                &dl,
                &tmp.path().join("lib"),
            ),
            &FileProbe,
        )
        .unwrap();

        assert!(
            old_lib.exists(),
            "keep_old_versions keeps the replaced file"
        );
        assert!(
            outcome.removed_paths.is_empty(),
            "no removed paths reported"
        );
        // 旧台账行由 api 层保留（removed_paths 为空 → 不删 ledger 行）。
        assert_eq!(outcome.files.len(), 1, "outcome carries only the new file");
    }

    struct FailingProbe;

    impl library::MediaProbe for FailingProbe {
        fn probe(
            &self,
            _: &std::path::Path,
        ) -> Result<library::FileQuality, library::LibraryError> {
            Err(library::LibraryError::Probe(
                "Invalid data found when processing input".into(),
            ))
        }
    }

    /// S1: a title-only "upgrade" (probe failed) must never delete the owned file.
    #[test]
    fn wash_cut_probe_failure_keeps_owned_file_and_fact() {
        let tmp = tempfile::tempdir().unwrap();
        let media = media_movie();
        let filter = movie_filter();
        let sub = movie_sub(&media, &filter, true);
        let old_lib = tmp.path().join("lib/old.mkv");
        fs::create_dir_all(old_lib.parent().unwrap()).unwrap();
        write_probed(&old_lib, "1080p", "h264", "");
        let mut facts = SubscribeFacts::default();
        facts.upsert(
            None,
            None,
            QualityFact {
                score: 50,
                path: Some(old_lib.display().to_string()),
            },
        );
        facts.set_quality(
            old_lib.display().to_string(),
            release::parse("The.Matrix.1999.1080p.BluRay.x264"),
        );
        let better = torrent(
            "The.Matrix.1999.2160p.BluRay.x265-NEW",
            "https://pt.example/dl/better",
        );
        let src = tmp.path().join("better.mkv");
        fs::write(&src, b"garbage").unwrap();
        let dl = MemoryDownloader::new(tmp.path().join("stage"));
        map_file(&dl, &better, src);

        let outcome = subscribe::run_with_probe(
            run_input(
                &sub,
                &media,
                &filter,
                vec![better],
                facts,
                &dl,
                &tmp.path().join("lib"),
            ),
            &FailingProbe,
        )
        .unwrap();

        assert_eq!(
            dl.added().len(),
            1,
            "title looks like an upgrade, so it is downloaded"
        );
        assert!(
            old_lib.exists(),
            "unprobed replacement must not delete the owned file"
        );
        // Review M-4: only the unapproved new copy is withdrawn; the row stays
        // active (neither transferred nor rejected) until a probe decides.
        assert!(
            !outcome
                .removed_paths
                .contains(&old_lib.display().to_string()),
            "{:?}",
            outcome.removed_paths
        );
        assert!(outcome.transferred_enclosures.is_empty());
        assert!(outcome.rejected_enclosures.is_empty());
        let fact = outcome.facts.movie().unwrap();
        assert_eq!(
            fact.path.as_deref(),
            Some(old_lib.display().to_string().as_str())
        );
        assert_eq!(fact.score, 50);
    }

    /// H1: an owned slot with an in-flight upgrade takes no further upgrades;
    /// without the in-flight mark the same candidate is an upgrade.
    #[test]
    fn in_flight_upgrade_blocks_more_upgrades_for_that_slot() {
        let media = media_movie();
        let filter = movie_filter();
        let sub = movie_sub(&media, &filter, true);
        let mut facts = SubscribeFacts::default();
        facts.replace(
            None,
            None,
            QualityFact {
                score: 1,
                path: Some("/lib/old.mkv".into()),
            },
        );
        facts.set_quality(
            "/lib/old.mkv".into(),
            release::parse("The.Matrix.1999.1080p.WEB-DL.x264"),
        );
        let title = "The.Matrix.1999.2160p.BluRay.x265-OTHER";
        let candidate = filter::ScoredTorrent {
            release: release::parse(title),
            torrent: torrent(title, "https://pt.example/dl/other"),
            score: 100,
        };
        assert_eq!(
            subscribe::choose(
                &sub,
                Some(&filter),
                std::slice::from_ref(&candidate),
                &facts
            )
            .len(),
            1
        );
        facts.mark_in_flight(None, None);
        assert!(subscribe::choose(&sub, Some(&filter), &[candidate], &facts).is_empty());
        facts.retain_owned();
        assert!(
            !facts.is_in_flight(None, None),
            "in-flight marks are transient"
        );
    }
}

fn run_input<'a>(
    subscribe: &'a Subscribe,
    media: &'a Media,
    filter: &'a Filter,
    torrents: Vec<Torrent>,
    facts: SubscribeFacts,
    downloader: &'a MemoryDownloader,
    library_root: &'a Path,
) -> RunInput<'a, MemoryDownloader> {
    RunInput {
        subscribe,
        media,
        filter,
        wash_filter: None,
        torrents,
        search_keywords: vec![],
        facts,
        downloader,
        library_root,
        // Files that are published need the Library/root they land in.
        library_id: Some(domain::LibraryId::new()),
        root_id: Some("test-root".into()),
        config_revision: None,
        transfer_mode: Some(TransferMode::Copy),
        scrape: false,
        hooks: None,
        policy_hooks: None,
        submitter: Some(downloader),
        naming: None,
        preserve_removed: false,
        overlap: Default::default(),
        absolute: None,
        renamed_destinations: Default::default(),
    }
}
