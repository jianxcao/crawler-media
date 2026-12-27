-- Sole current Library database definition. No historical layouts or upgrades.
--
-- `auto_vacuum = INCREMENTAL` is part of this layout, but it cannot be declared
-- here: SQLite only rewrites that header flag while the file has no tables *and*
-- is not in WAL mode, so a `PRAGMA auto_vacuum` in this batch (inside a write
-- transaction, after the connection policy turned on WAL) would be a silent no-op.
-- The create path sets it before the first table exists
-- (`open.rs::apply_auto_vacuum_on_create`).

CREATE TABLE media (
 media_id TEXT PRIMARY KEY NOT NULL, kind TEXT NOT NULL CHECK(kind IN ('movie','tv','video')),
 title TEXT NOT NULL, original_title TEXT, year INTEGER CHECK(year IS NULL OR year BETWEEN 0 AND 9999),
 identity_state TEXT NOT NULL CHECK(identity_state IN ('provisional','confirmed','merging','retired')),
 aliases_display_json TEXT NOT NULL DEFAULT '[]' CHECK(json_valid(aliases_display_json)),
 metadata_revision INTEGER NOT NULL DEFAULT 0, survivor_id TEXT REFERENCES media(media_id),
 UNIQUE(media_id,kind), CHECK((identity_state='retired')=(survivor_id IS NOT NULL)), CHECK(survivor_id IS NULL OR survivor_id<>media_id)
);
CREATE INDEX media_title ON media(kind,title,year,media_id);
CREATE INDEX media_survivor ON media(survivor_id) WHERE survivor_id IS NOT NULL;
CREATE TABLE media_aliases (
 source TEXT NOT NULL CHECK(source IN ('tmdb','douban','tvdb','bangumi','anilist')),
 kind TEXT NOT NULL, external_id TEXT NOT NULL, media_id TEXT NOT NULL,
 is_refresh_target INTEGER NOT NULL DEFAULT 0 CHECK(is_refresh_target IN (0,1)),
 PRIMARY KEY(source,kind,external_id), FOREIGN KEY(media_id,kind) REFERENCES media(media_id,kind)
);
CREATE INDEX alias_media ON media_aliases(media_id,source);
CREATE UNIQUE INDEX alias_target ON media_aliases(media_id,source,kind) WHERE is_refresh_target=1;
CREATE TABLE media_metadata_sources (
 media_id TEXT NOT NULL REFERENCES media(media_id), entity_scope TEXT NOT NULL,
 season INTEGER NOT NULL DEFAULT -1, episode INTEGER NOT NULL DEFAULT -1,
 source TEXT NOT NULL CHECK(source IN ('tmdb','douban','tvdb','bangumi','anilist','fanart')),
 locale TEXT NOT NULL, provider_entity_id TEXT NOT NULL, provider_work_id TEXT NOT NULL,
 normalized_json TEXT NOT NULL CHECK(json_valid(normalized_json)),
 present_fields_json TEXT NOT NULL CHECK(json_valid(present_fields_json)),
 selection_origins_json TEXT NOT NULL CHECK(json_valid(selection_origins_json)),
 fetched_at INTEGER NOT NULL, source_revision INTEGER NOT NULL CHECK(source_revision>=0),
 PRIMARY KEY(media_id,entity_scope,season,episode,source,locale),
 CHECK((entity_scope='work' AND season=-1 AND episode=-1) OR
       (entity_scope='season' AND season>=0 AND episode=-1) OR
       (entity_scope='episode' AND season>=0 AND episode>=0))
);
CREATE TABLE media_metadata (
 media_id TEXT NOT NULL REFERENCES media(media_id), locale TEXT NOT NULL,
 title TEXT NOT NULL, original_title TEXT, year INTEGER, overview TEXT, release_date TEXT,
 rating REAL CHECK(rating IS NULL OR rating BETWEEN 0 AND 10), runtime_minutes INTEGER CHECK(runtime_minutes IS NULL OR runtime_minutes>=0),
 language TEXT, genres_json TEXT NOT NULL DEFAULT '[]' CHECK(json_valid(genres_json)),
 countries_json TEXT NOT NULL DEFAULT '[]' CHECK(json_valid(countries_json)),
 poster_url TEXT, backdrop_url TEXT, details_json TEXT NOT NULL DEFAULT '{}' CHECK(json_valid(details_json)),
 field_origins_json TEXT NOT NULL DEFAULT '{}' CHECK(json_valid(field_origins_json)),
 revision INTEGER NOT NULL CHECK(revision>=0), PRIMARY KEY(media_id,locale)
);
-- Season display derives from library_units/library_files; episode display
-- uses media_episodes. There is no separate wide season projection.
CREATE TABLE media_episodes (
 media_id TEXT NOT NULL REFERENCES media(media_id), season INTEGER NOT NULL CHECK(season>=0),
 episode INTEGER NOT NULL CHECK(episode>=0), locale TEXT NOT NULL, title TEXT, overview TEXT, air_date TEXT,
 runtime_minutes INTEGER, rating REAL, still_url TEXT,
 details_json TEXT NOT NULL DEFAULT '{}' CHECK(json_valid(details_json)),
 field_origins_json TEXT NOT NULL DEFAULT '{}' CHECK(json_valid(field_origins_json)), revision INTEGER NOT NULL,
 PRIMARY KEY(media_id,season,episode,locale)
);
CREATE TABLE media_metadata_overrides (
 media_id TEXT NOT NULL REFERENCES media(media_id), entity_scope TEXT NOT NULL, season INTEGER NOT NULL,
 episode INTEGER NOT NULL, locale TEXT NOT NULL, fields_json TEXT NOT NULL CHECK(json_valid(fields_json)), revision INTEGER NOT NULL,
 PRIMARY KEY(media_id,entity_scope,season,episode,locale),
 CHECK((entity_scope='work' AND season=-1 AND episode=-1) OR (entity_scope='season' AND season>=0 AND episode=-1) OR (entity_scope='episode' AND season>=0 AND episode>=0))
);
CREATE TABLE libraries (
 library_id TEXT PRIMARY KEY NOT NULL, kind TEXT NOT NULL CHECK(kind IN ('movie','tv','video')), name TEXT NOT NULL,
 lifecycle_state TEXT NOT NULL DEFAULT 'ready' CHECK(lifecycle_state IN ('ready','frozen','draining','reindexing','failed')),
 config_revision INTEGER NOT NULL DEFAULT 0, integrity_state TEXT NOT NULL DEFAULT 'unknown' CHECK(integrity_state IN ('unknown','clean','failed')),
 display_locale TEXT NOT NULL DEFAULT '', is_default INTEGER NOT NULL DEFAULT 0 CHECK(is_default IN (0,1)), sort_order INTEGER NOT NULL DEFAULT 0,
 access_mode TEXT NOT NULL DEFAULT 'everyone', admin_visible INTEGER NOT NULL DEFAULT 1,
 member_ids_json TEXT NOT NULL DEFAULT '[]' CHECK(json_valid(member_ids_json)),
 detect_intros INTEGER NOT NULL DEFAULT 0, enable_fingerprint INTEGER NOT NULL DEFAULT 0,
 cover_path TEXT, cover_revision INTEGER NOT NULL DEFAULT 0, match_rules_json TEXT NOT NULL DEFAULT '[]' CHECK(json_valid(match_rules_json)),
 default_filter_id TEXT, realtime_watch INTEGER NOT NULL DEFAULT 1, generate_thumbnails INTEGER NOT NULL DEFAULT 1,
 extract_chapter_images INTEGER NOT NULL DEFAULT 0, exclude_from_home INTEGER NOT NULL DEFAULT 0, auto_series_collections INTEGER NOT NULL DEFAULT 1,
 UNIQUE(library_id,kind)
);
CREATE UNIQUE INDEX library_default ON libraries(kind) WHERE is_default=1;
CREATE TABLE library_roots (
 root_id TEXT PRIMARY KEY NOT NULL, library_id TEXT NOT NULL REFERENCES libraries(library_id),
 path_key TEXT NOT NULL UNIQUE CHECK(substr(path_key,1,1)='/' AND instr(path_key,'//')=0 AND instr(path_key,'/./')=0 AND instr(path_key,'/../')=0 AND path_key NOT LIKE '%/.' AND path_key NOT LIKE '%/..' AND (path_key='/' OR path_key NOT LIKE '%/')), display_path TEXT NOT NULL, enabled INTEGER NOT NULL DEFAULT 1,
 sort_order INTEGER NOT NULL DEFAULT 0, UNIQUE(root_id,library_id)
);
CREATE INDEX roots_library ON library_roots(library_id,sort_order,root_id);
CREATE TABLE library_files (
 file_id TEXT PRIMARY KEY NOT NULL, library_id TEXT NOT NULL, root_id TEXT NOT NULL, media_id TEXT NOT NULL, kind TEXT NOT NULL,
 path_key TEXT NOT NULL UNIQUE CHECK(substr(path_key,1,1)='/' AND instr(path_key,'//')=0 AND instr(path_key,'/./')=0 AND instr(path_key,'/../')=0 AND path_key NOT LIKE '%/.' AND path_key NOT LIKE '%/..' AND (path_key='/' OR path_key NOT LIKE '%/')), display_path TEXT NOT NULL, presence_state TEXT NOT NULL CHECK(presence_state IN ('present','missing','unknown')),
 publication_state TEXT NOT NULL CHECK(publication_state IN ('pending','published')),
 file_revision INTEGER NOT NULL CHECK(file_revision>0), source_version TEXT NOT NULL,
 size_bytes INTEGER CHECK(size_bytes IS NULL OR size_bytes>=0), stat_known INTEGER NOT NULL DEFAULT 0,
 mtime_ns INTEGER, created_ns INTEGER, source_digest TEXT, missing_at INTEGER,
 source_path TEXT, transfer_mode TEXT CHECK(transfer_mode IS NULL OR transfer_mode IN ('hardlink','copy','move')),
 resolution TEXT, codec TEXT, hdr TEXT, hdr_observed INTEGER NOT NULL DEFAULT 0 CHECK(hdr_observed IN (0,1)),
 quality_source TEXT NOT NULL CHECK(quality_source IN ('probe','release')),
 confidence TEXT NOT NULL CHECK(confidence IN ('high','low')), filter_score INTEGER, release_quality TEXT,
 duration_ms INTEGER CHECK(duration_ms IS NULL OR duration_ms>=0), tracks_version INTEGER NOT NULL DEFAULT 0,
 poster_path TEXT, backdrop_path TEXT, still_path TEXT,
 poster_path_key TEXT, backdrop_path_key TEXT, still_path_key TEXT,
 parent_dir_key TEXT GENERATED ALWAYS AS (CASE WHEN rtrim(path_key, replace(path_key, '/', '')) = '/' THEN '/' ELSE substr(rtrim(path_key, replace(path_key, '/', '')), 1, length(rtrim(path_key, replace(path_key, '/', ''))) - 1) END) VIRTUAL,
 has_poster INTEGER NOT NULL DEFAULT 0, has_backdrop INTEGER NOT NULL DEFAULT 0, has_still INTEGER NOT NULL DEFAULT 0,
 strm_from_revision INTEGER, strm_from_source_version TEXT,
 CHECK((strm_from_revision IS NULL) = (strm_from_source_version IS NULL)),
 CHECK((poster_path IS NULL) = (poster_path_key IS NULL)),
 CHECK((backdrop_path IS NULL) = (backdrop_path_key IS NULL)),
 CHECK((still_path IS NULL) = (still_path_key IS NULL)),
 UNIQUE(file_id,library_id,media_id),
 FOREIGN KEY(root_id,library_id) REFERENCES library_roots(root_id,library_id),
 FOREIGN KEY(library_id,kind) REFERENCES libraries(library_id,kind), FOREIGN KEY(media_id,kind) REFERENCES media(media_id,kind)
);
CREATE INDEX files_library_media ON library_files(library_id,media_id,file_id);
CREATE INDEX files_library_file ON library_files(library_id,file_id);
CREATE INDEX files_media_library ON library_files(media_id,library_id,file_id);
CREATE INDEX files_root_path ON library_files(root_id,path_key);
CREATE INDEX files_kind_path ON library_files(kind,path_key);
CREATE INDEX files_presence ON library_files(library_id,presence_state,file_id);
CREATE INDEX files_roster_stats ON library_files(library_id,presence_state,publication_state,path_key);
CREATE INDEX files_missing ON library_files(library_id,missing_at,file_id) WHERE missing_at IS NOT NULL;
CREATE INDEX files_parent_dir_key ON library_files(parent_dir_key,path_key,file_id);
CREATE INDEX files_poster_path_key ON library_files(poster_path_key,file_id) WHERE poster_path_key IS NOT NULL;
CREATE INDEX files_backdrop_path_key ON library_files(backdrop_path_key,file_id) WHERE backdrop_path_key IS NOT NULL;
CREATE INDEX files_still_path_key ON library_files(still_path_key,file_id) WHERE still_path_key IS NOT NULL;
CREATE TABLE file_details (
 file_id TEXT PRIMARY KEY NOT NULL REFERENCES library_files(file_id) ON DELETE CASCADE,
 source_revision INTEGER NOT NULL, source_version TEXT NOT NULL, tracks_version INTEGER NOT NULL,
 video_json TEXT, audio_json TEXT NOT NULL DEFAULT '[]', subtitle_json TEXT NOT NULL DEFAULT '[]', chapters_json TEXT,
 fingerprint_json TEXT, outro_fingerprint_json TEXT, format_duration_ms INTEGER,
 CHECK(json_valid(audio_json)), CHECK(json_valid(subtitle_json)), CHECK(video_json IS NULL OR json_valid(video_json)), CHECK(chapters_json IS NULL OR json_valid(chapters_json))
);
-- WITHOUT ROWID: the primary key is a composite of NOT NULL columns and the row
-- carries nothing but that key, so the table *is* its primary key. A rowid table
-- would need a second b-tree (the PK autoindex) holding the same bytes; here both
-- the PK seek and the PK-ordered walk use one b-tree, and the secondary indexes
-- already contain every PK column, so they do not widen.
CREATE TABLE library_file_units (
 file_id TEXT NOT NULL, library_id TEXT NOT NULL, media_id TEXT NOT NULL, season INTEGER NOT NULL, episode INTEGER NOT NULL,
 PRIMARY KEY(file_id,season,episode), UNIQUE(library_id,media_id,season,episode,file_id),
 FOREIGN KEY(file_id,library_id,media_id) REFERENCES library_files(file_id,library_id,media_id) ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED,
 CHECK((season=-1 AND episode=-1) OR (season>=0 AND episode>=0))
) WITHOUT ROWID;
CREATE INDEX coverage_media ON library_file_units(media_id,season,episode,library_id,file_id);
CREATE TABLE library_units (
 library_id TEXT NOT NULL, media_id TEXT NOT NULL, season INTEGER NOT NULL, episode INTEGER NOT NULL,
 file_count INTEGER NOT NULL CHECK(file_count>0), available_file_count INTEGER NOT NULL CHECK(available_file_count BETWEEN 0 AND file_count),
 preferred_file_id TEXT, unit_revision INTEGER NOT NULL,
 PRIMARY KEY(library_id,media_id,season,episode),
 FOREIGN KEY(library_id) REFERENCES libraries(library_id), FOREIGN KEY(media_id) REFERENCES media(media_id),
 FOREIGN KEY(library_id,media_id,season,episode,preferred_file_id) REFERENCES library_file_units(library_id,media_id,season,episode,file_id) DEFERRABLE INITIALLY DEFERRED,
 CHECK((season=-1 AND episode=-1) OR (season>=0 AND episode>=0)), CHECK(available_file_count=0 OR preferred_file_id IS NOT NULL)
);
CREATE INDEX units_media_scope ON library_units(media_id,season,episode,library_id);
CREATE INDEX units_protocol_order ON library_units(library_id,season ASC,episode ASC,media_id ASC);
CREATE TABLE library_metadata_inputs (
 library_id TEXT NOT NULL, media_id TEXT NOT NULL REFERENCES media(media_id), entity_scope TEXT NOT NULL,
 season INTEGER NOT NULL, episode INTEGER NOT NULL, locale TEXT NOT NULL, input_key TEXT NOT NULL,
 root_id TEXT NOT NULL, path_key TEXT NOT NULL CHECK(substr(path_key,1,1)='/' AND instr(path_key,'//')=0 AND instr(path_key,'/./')=0 AND instr(path_key,'/../')=0 AND path_key NOT LIKE '%/.' AND path_key NOT LIKE '%/..' AND (path_key='/' OR path_key NOT LIKE '%/')), parse_state TEXT NOT NULL CHECK(parse_state IN ('valid','invalid','unknown','missing')),
 source_version TEXT NOT NULL, fields_json TEXT NOT NULL CHECK(json_valid(fields_json)),
 present_fields_json TEXT NOT NULL CHECK(json_valid(present_fields_json)),
 provenance_json TEXT NOT NULL DEFAULT '{}' CHECK(json_valid(provenance_json)),
 export_id TEXT, export_digest TEXT, export_fields_json TEXT CHECK(export_fields_json IS NULL OR json_valid(export_fields_json)), revision INTEGER NOT NULL,
 PRIMARY KEY(library_id,media_id,entity_scope,season,episode,locale,input_key),
 FOREIGN KEY(root_id,library_id) REFERENCES library_roots(root_id,library_id),
 CHECK((entity_scope='work' AND season=-1 AND episode=-1) OR (entity_scope='season' AND season>=0 AND episode=-1) OR (entity_scope='episode' AND season>=0 AND episode>=0))
);
CREATE INDEX metadata_input_path ON library_metadata_inputs(root_id,path_key);
CREATE INDEX metadata_inputs_library_path ON library_metadata_inputs(library_id,path_key);
-- `media_id` is an FK to media(media_id) but the PK starts with library_id, so
-- deleting a media row could not reach its NFO inputs through the PK prefix.
CREATE INDEX metadata_inputs_media ON library_metadata_inputs(media_id);
-- Cards store only consumed identity/sort/display fields. Alias membership and
-- NFO inputs remain in their authoritative tables instead of copied columns.
CREATE TABLE library_items (
 search_rowid INTEGER PRIMARY KEY,
 library_id TEXT NOT NULL REFERENCES libraries(library_id), media_id TEXT NOT NULL REFERENCES media(media_id), kind TEXT NOT NULL,
 title TEXT NOT NULL, title_sort TEXT NOT NULL, year INTEGER, identity_state TEXT NOT NULL,
 metadata_revision INTEGER NOT NULL, item_revision INTEGER NOT NULL,
 protocol_title_key TEXT NOT NULL DEFAULT '', protocol_original_title_key TEXT NOT NULL DEFAULT '', query_projection_revision INTEGER NOT NULL DEFAULT 0,
 query_config_revision INTEGER NOT NULL DEFAULT 0,
 release_date_sort TEXT NOT NULL DEFAULT '', rating_sort REAL NOT NULL DEFAULT -1, runtime_sort INTEGER NOT NULL DEFAULT 0,
 language TEXT, added_at_sort INTEGER NOT NULL, size_bytes INTEGER, size_sort INTEGER NOT NULL DEFAULT 0,
 resolution_rank INTEGER NOT NULL DEFAULT 0, hdr INTEGER NOT NULL DEFAULT 0, scraped INTEGER NOT NULL DEFAULT 0,
 missing INTEGER NOT NULL DEFAULT 0, stable_shuffle_key TEXT NOT NULL,
 file_count INTEGER NOT NULL CHECK(file_count>0), available_file_count INTEGER NOT NULL,
 missing_file_count INTEGER NOT NULL DEFAULT 0, unknown_file_count INTEGER NOT NULL DEFAULT 0,
 distinct_episode_count INTEGER NOT NULL DEFAULT 0, distinct_season_count INTEGER NOT NULL DEFAULT 0,
 preferred_file_id TEXT, poster_ref TEXT, backdrop_ref TEXT, has_still INTEGER NOT NULL DEFAULT 0,
 search_text TEXT NOT NULL DEFAULT '',
 first_owned_season INTEGER, first_owned_episode INTEGER,
 UNIQUE(library_id,media_id),
 FOREIGN KEY(preferred_file_id,library_id,media_id) REFERENCES library_files(file_id,library_id,media_id) DEFERRABLE INITIALLY DEFERRED,
 CHECK(available_file_count>=0 AND missing_file_count>=0 AND unknown_file_count>=0),
 CHECK(available_file_count+missing_file_count+unknown_file_count=file_count), CHECK(available_file_count=0 OR preferred_file_id IS NOT NULL),
 CHECK(missing=(missing_file_count>0))
);
CREATE VIRTUAL TABLE library_search_fts USING fts5(search_text,people,content='',contentless_delete=1,tokenize='trigram');
CREATE INDEX items_search_prefix ON library_items(library_id,protocol_title_key,title_sort,media_id);
CREATE INDEX items_search_title ON library_items(title_sort,media_id,library_id,search_rowid);
CREATE INDEX items_media ON library_items(media_id,library_id);
CREATE INDEX items_title ON library_items(library_id,title_sort,media_id);
CREATE INDEX items_added ON library_items(library_id,added_at_sort,media_id);
CREATE INDEX items_release ON library_items(library_id,release_date_sort,media_id);
CREATE INDEX items_rating ON library_items(library_id,rating_sort,media_id);
CREATE INDEX items_runtime ON library_items(library_id,runtime_sort,media_id);
CREATE INDEX items_size ON library_items(library_id,size_sort,media_id);
CREATE INDEX items_roster_stats ON library_items(library_id,size_bytes);
CREATE INDEX items_resolution ON library_items(library_id,resolution_rank,media_id);
CREATE INDEX items_shuffle ON library_items(library_id,stable_shuffle_key,media_id);
CREATE INDEX items_protocol_name_asc ON library_items(library_id,protocol_title_key ASC,title ASC,media_id ASC);
CREATE INDEX items_protocol_name_desc ON library_items(library_id,protocol_title_key DESC,title ASC,media_id ASC);
CREATE INDEX items_protocol_default ON library_items(library_id,added_at_sort DESC,protocol_title_key DESC,media_id ASC);
CREATE INDEX items_protocol_default_explicit ON library_items(library_id,added_at_sort DESC,protocol_title_key DESC,title ASC,media_id ASC);
-- WITHOUT ROWID: composite NOT NULL primary key and no payload columns.
-- `media_id` is the *second* key column: with the old order
-- (library_id, term_kind, term_value, media_id) a per-card read could not seek,
-- so the table was stored three times (key b-tree + `terms_media` +
-- `terms_value`). This order makes the per-card read
-- (`query_projection/browse.rs::read_terms`), the term delete in `sync_terms`,
-- and the `library_items` FK child lookup plain key prefixes, which is what
-- `terms_media` used to supply — at the cost of a whole second b-tree.
CREATE TABLE library_item_terms (
 library_id TEXT NOT NULL, term_kind TEXT NOT NULL CHECK(term_kind IN ('genre','country','resolution','decade','runtime','language','rating','hdr','stock','collection','studio')),
 term_value TEXT NOT NULL, media_id TEXT NOT NULL, PRIMARY KEY(library_id,media_id,term_kind,term_value),
 FOREIGN KEY(library_id,media_id) REFERENCES library_items(library_id,media_id) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE INDEX terms_value ON library_item_terms(term_kind,term_value,library_id,media_id);
-- WITHOUT ROWID: composite NOT NULL primary key, row is the key (secondary
-- indexes already carry every PK column, so none of them widens).
CREATE TABLE library_protocol_terms (
 library_id TEXT NOT NULL, media_id TEXT NOT NULL,
 term_kind TEXT NOT NULL CHECK(term_kind IN ('genre','studio')), term_value TEXT NOT NULL,
 PRIMARY KEY(library_id,term_kind,term_value,media_id),
 FOREIGN KEY(library_id,media_id) REFERENCES library_items(library_id,media_id) ON DELETE CASCADE
) WITHOUT ROWID;
-- `protocol_terms_value` was dropped by the 2026-10-26 schema audit: no statement
-- reaches it. The one term predicate that exists
-- (`library_query/protocol/membership.rs:17`) carries `library_id` AND `media_id`
-- as equalities, so it seeks the primary key directly; the projection read
-- (`query_projection/browse.rs::read_terms`) seeks `protocol_terms_media`.
-- A (term_kind, term_value) index has no reader, and on a 20k-card fixture it cost
-- a third of the table's own b-trees (1.63 MB of 5.0 MB).
CREATE INDEX protocol_terms_media ON library_protocol_terms(library_id,media_id,term_kind,term_value);
-- WITHOUT ROWID: composite NOT NULL primary key plus one narrow TEXT column
-- (`wire_id`). The PK prefix (library_id, media_id) read in
-- query_projection/people.rs becomes a direct b-tree seek instead of
-- autoindex-then-table.
CREATE TABLE library_protocol_people (
 library_id TEXT NOT NULL, media_id TEXT NOT NULL,
 role TEXT NOT NULL CHECK(role IN ('Actor','Director','Writer')),
 name_key TEXT NOT NULL, tmdb_id TEXT NOT NULL, wire_id TEXT NOT NULL,
 display_name TEXT NOT NULL, character TEXT, image_url TEXT,
 PRIMARY KEY(library_id,media_id,role,name_key,tmdb_id),
 FOREIGN KEY(library_id,media_id) REFERENCES library_items(library_id,media_id) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE INDEX protocol_people_wire ON library_protocol_people(wire_id,image_url DESC,library_id,media_id,role,name_key,tmdb_id);
-- `protocol_people_name` (role,name_key,...) was dropped by the 2026-10-26 schema
-- audit: nothing seeks it. The only person predicate
-- (`library_query/protocol/membership.rs:21`) starts from `wire_id`/`tmdb_id` and
-- compares `name_key` only as a suffix of an aliased row, which a
-- (role,name_key) prefix cannot serve.
--
-- `tmdb_id` leads this index (it used to lead with `role`): the only predicate is
-- `a.tmdb_id IN (...) AND a.role = p.role`, which cannot seek a `role`-first key
-- and degraded to a full index scan. Same bytes, usable key.
CREATE INDEX protocol_people_tmdb ON library_protocol_people(tmdb_id,role,library_id,media_id);
CREATE TABLE library_query_counts (
 library_id TEXT NOT NULL REFERENCES libraries(library_id) ON DELETE CASCADE,
 surface TEXT NOT NULL CHECK(surface IN ('browse','protocol_work','protocol_entity')),
 dimension TEXT NOT NULL, value TEXT NOT NULL, member_count INTEGER NOT NULL CHECK(member_count>=0),
 PRIMARY KEY(library_id,surface,dimension,value)
);
CREATE TABLE library_query_config (
 id INTEGER PRIMARY KEY CHECK(id=1), default_locale TEXT, revision INTEGER NOT NULL DEFAULT 0
);
INSERT INTO library_query_config(id) VALUES (1);
CREATE TABLE collections (
 id TEXT PRIMARY KEY NOT NULL, user_id TEXT, visibility TEXT NOT NULL CHECK(visibility IN ('private','public')),
 name TEXT NOT NULL, sort_order INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL, deleting INTEGER NOT NULL DEFAULT 0 CHECK(deleting IN (0,1)),
 CHECK((visibility='private' AND user_id IS NOT NULL) OR (visibility='public' AND user_id IS NULL))
);
CREATE INDEX collections_owner ON collections(user_id,sort_order,id);
CREATE TABLE collection_items (
 collection_id TEXT NOT NULL REFERENCES collections(id) ON DELETE CASCADE, media_id TEXT NOT NULL REFERENCES media(media_id),
 sort_order INTEGER NOT NULL DEFAULT 0, added_at INTEGER NOT NULL, PRIMARY KEY(collection_id,media_id)
);
CREATE INDEX collection_media ON collection_items(media_id,collection_id);
CREATE INDEX collection_items_order ON collection_items(collection_id,sort_order,added_at,media_id);
CREATE TABLE playback_units (
 user_id TEXT NOT NULL, media_id TEXT NOT NULL REFERENCES media(media_id), season INTEGER NOT NULL, episode INTEGER NOT NULL,
 played INTEGER NOT NULL DEFAULT 0 CHECK(played IN (0,1)), has_played_assertion INTEGER NOT NULL DEFAULT 0 CHECK(has_played_assertion IN (0,1)),
 played_changed_at_ms INTEGER, favorite INTEGER NOT NULL DEFAULT 0 CHECK(favorite IN (0,1)), favorite_at INTEGER NOT NULL DEFAULT 0,
 play_count INTEGER NOT NULL DEFAULT 0 CHECK(play_count>=0), watch_activity_at INTEGER NOT NULL DEFAULT 0,
 position_ms INTEGER NOT NULL DEFAULT 0 CHECK(position_ms>=0), duration_ms INTEGER CHECK(duration_ms IS NULL OR duration_ms>=0),
 resume_file_id TEXT, resume_file_revision INTEGER, resume_source_version TEXT, timeline_mode TEXT CHECK(timeline_mode IS NULL OR timeline_mode='full_file'),
 tracks_version INTEGER, audio_track TEXT, subtitle_track TEXT,
 PRIMARY KEY(user_id,media_id,season,episode), CHECK((season=-1 AND episode=-1) OR (season>=0 AND episode>=-1)),
 CHECK((has_played_assertion=0 AND played=0 AND played_changed_at_ms IS NULL) OR (has_played_assertion=1 AND played_changed_at_ms IS NOT NULL)),
 CHECK((resume_file_id IS NULL AND resume_file_revision IS NULL AND resume_source_version IS NULL AND timeline_mode IS NULL AND position_ms=0 AND duration_ms IS NULL AND tracks_version IS NULL AND audio_track IS NULL AND subtitle_track IS NULL) OR
       (resume_file_id IS NOT NULL AND resume_file_revision IS NOT NULL AND resume_file_revision>0 AND resume_source_version IS NOT NULL AND timeline_mode IS NOT NULL)),
 CHECK((audio_track IS NULL AND subtitle_track IS NULL) OR tracks_version IS NOT NULL)
);
CREATE INDEX playback_unit_media ON playback_units(media_id,user_id,season,episode);
CREATE INDEX playback_activity ON playback_units(user_id,media_id,watch_activity_at DESC,season,episode);
-- WITHOUT ROWID: composite NOT NULL primary key over four small counters and
-- four nullable coordinates; both secondary indexes already carry every PK
-- column. PK reads (the summary read path) stop paying for a second b-tree.
CREATE TABLE user_library_items (
 user_id TEXT NOT NULL, library_id TEXT NOT NULL, media_id TEXT NOT NULL,
 seen INTEGER NOT NULL, played INTEGER NOT NULL, favorite INTEGER NOT NULL, last_played_at INTEGER NOT NULL DEFAULT 0,
 favorite_at INTEGER NOT NULL DEFAULT 0, owned_episode_count INTEGER NOT NULL DEFAULT 0, completed_episode_count INTEGER NOT NULL DEFAULT 0,
 next_season INTEGER, next_episode INTEGER, resume_season INTEGER, resume_episode INTEGER, summary_revision INTEGER NOT NULL,
 activity_next_season INTEGER, activity_next_episode INTEGER, activity_season INTEGER, activity_episode INTEGER,
 activity_at INTEGER NOT NULL DEFAULT 0, activity_present INTEGER NOT NULL DEFAULT 0 CHECK(activity_present IN(0,1)),
 all_watch_at INTEGER NOT NULL DEFAULT 0, resume_activity_at INTEGER NOT NULL DEFAULT 0,
 PRIMARY KEY(user_id,library_id,media_id), FOREIGN KEY(library_id,media_id) REFERENCES library_items(library_id,media_id) ON DELETE CASCADE,
 CHECK(completed_episode_count BETWEEN 0 AND owned_episode_count)
) WITHOUT ROWID;
CREATE INDEX user_items_media ON user_library_items(library_id,media_id,user_id);
CREATE INDEX user_items_activity ON user_library_items(user_id,library_id,last_played_at DESC,media_id DESC);
CREATE INDEX user_items_next ON user_library_items(user_id,activity_at DESC,media_id,library_id) WHERE next_season IS NOT NULL;
CREATE INDEX user_items_resume ON user_library_items(user_id,resume_activity_at DESC,media_id,library_id) WHERE resume_season IS NOT NULL;
CREATE INDEX user_items_home ON user_library_items(user_id,activity_at DESC,media_id,library_id)
 WHERE activity_present=1 AND (activity_next_season IS NOT NULL OR resume_season IS NOT NULL);
CREATE TABLE user_library_continue_units (
 user_id TEXT NOT NULL, library_id TEXT NOT NULL, media_id TEXT NOT NULL, season INTEGER NOT NULL, episode INTEGER NOT NULL,
 position_ms INTEGER NOT NULL CHECK(position_ms>=0), watch_activity_at INTEGER NOT NULL,
 PRIMARY KEY(user_id,library_id,media_id,season,episode),
 FOREIGN KEY(user_id,library_id,media_id) REFERENCES user_library_items(user_id,library_id,media_id) ON DELETE CASCADE,
 FOREIGN KEY(library_id,media_id,season,episode) REFERENCES library_units(library_id,media_id,season,episode) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE INDEX user_continue_scope ON user_library_continue_units(user_id,media_id,season,episode,library_id);
CREATE INDEX user_continue_media ON user_library_continue_units(media_id,library_id,season,episode);
CREATE INDEX user_continue_integrity ON user_library_continue_units(library_id,media_id,user_id,season,episode);
CREATE INDEX user_continue_resume ON user_library_continue_units(user_id,watch_activity_at DESC,media_id,library_id,season,episode) WHERE position_ms>0;
CREATE INDEX user_continue_owner_resume ON user_library_continue_units(user_id,library_id,media_id,watch_activity_at DESC,season DESC,episode DESC) WHERE position_ms>0;
CREATE INDEX user_continue_owner_season_resume ON user_library_continue_units(user_id,library_id,media_id,season,watch_activity_at DESC,episode DESC) WHERE position_ms>0;
CREATE INDEX playback_played_episodes ON playback_units(user_id,media_id,season,episode) WHERE played<>0 AND season>=0 AND episode>=0;
CREATE TABLE playback_session_ids (
 user_id TEXT NOT NULL, device_id TEXT NOT NULL, play_session_id TEXT NOT NULL, item_id TEXT NOT NULL,
 media_id TEXT NOT NULL, season INTEGER NOT NULL, episode INTEGER NOT NULL, file_id TEXT NOT NULL, file_revision INTEGER NOT NULL CHECK(file_revision>0),
 source_version TEXT NOT NULL, library_id TEXT NOT NULL, config_revision INTEGER NOT NULL CHECK(config_revision>=0), timeline_mode TEXT NOT NULL CHECK(timeline_mode='full_file'),
 issued_at INTEGER NOT NULL, generation INTEGER NOT NULL CHECK(generation>=0), state TEXT NOT NULL CHECK(state IN ('pending','active','closed')),
 last_event_sequence INTEGER,
 PRIMARY KEY(user_id,device_id,play_session_id)
);
CREATE INDEX playback_session_ids_media ON playback_session_ids(media_id);
CREATE INDEX session_id_expiry ON playback_session_ids(issued_at);
CREATE INDEX session_generation ON playback_session_ids(user_id,device_id,generation DESC);
CREATE TABLE playback_sessions (
 user_id TEXT NOT NULL, device_id TEXT NOT NULL, media_id TEXT NOT NULL, season INTEGER NOT NULL, episode INTEGER NOT NULL,
 client TEXT, device_name TEXT, client_version TEXT, play_method TEXT NOT NULL DEFAULT 'local',
 position_ms INTEGER NOT NULL DEFAULT 0, start_position_ms INTEGER NOT NULL DEFAULT 0, duration_ms INTEGER,
 paused INTEGER NOT NULL DEFAULT 0, watched_ms INTEGER NOT NULL DEFAULT 0, rate_bps INTEGER NOT NULL DEFAULT 0,
 bytes_sent INTEGER NOT NULL DEFAULT 0, connections INTEGER NOT NULL DEFAULT 0, admin_ended INTEGER NOT NULL DEFAULT 0,
 started_at INTEGER NOT NULL, last_report_at INTEGER NOT NULL, file_id TEXT NOT NULL, file_revision INTEGER NOT NULL CHECK(file_revision>0),
 source_version TEXT NOT NULL, library_id TEXT NOT NULL, config_revision INTEGER NOT NULL CHECK(config_revision>=0), timeline_mode TEXT NOT NULL CHECK(timeline_mode='full_file'),
 tracks_version INTEGER, play_session_id TEXT NOT NULL, generation INTEGER NOT NULL CHECK(generation>=0),
 last_report_at_ms INTEGER NOT NULL DEFAULT 0, last_event_sequence INTEGER,
 strm_local_path TEXT,
 strm_target_revision INTEGER CHECK(strm_target_revision IS NULL OR strm_target_revision>0),
 strm_target_source_version TEXT,
 CHECK(
  (strm_local_path IS NULL AND strm_target_revision IS NULL AND strm_target_source_version IS NULL)
  OR (strm_local_path IS NOT NULL AND strm_target_revision IS NOT NULL AND strm_target_source_version IS NOT NULL)
 ),
 PRIMARY KEY(user_id,device_id)
);
CREATE INDEX playback_sessions_media ON playback_sessions(media_id);
-- Historic Playback facts survive file cleanup; orphan Media cleanup removes
-- owned sessions and per-user state through their Media identity.
CREATE TABLE playback_logs (
 id TEXT PRIMARY KEY NOT NULL, user_id TEXT NOT NULL, media_id TEXT NOT NULL, season INTEGER, episode INTEGER,
 client TEXT, device_name TEXT, device_id TEXT NOT NULL, play_method TEXT NOT NULL DEFAULT 'local',
 started_at INTEGER NOT NULL, ended_at INTEGER NOT NULL, watched_ms INTEGER NOT NULL DEFAULT 0,
 start_position_ms INTEGER NOT NULL DEFAULT 0, end_position_ms INTEGER NOT NULL DEFAULT 0, duration_ms INTEGER,
 completed INTEGER NOT NULL DEFAULT 0, admin_ended INTEGER NOT NULL DEFAULT 0,
 play_session_id TEXT NOT NULL, generation INTEGER NOT NULL, file_id TEXT NOT NULL, file_revision INTEGER NOT NULL, source_version TEXT NOT NULL, timeline_mode TEXT NOT NULL,
 UNIQUE(user_id,device_id,play_session_id,generation)
);
CREATE INDEX logs_user_started ON playback_logs(user_id,started_at DESC,id DESC);
CREATE INDEX logs_started ON playback_logs(started_at DESC,id DESC);
CREATE INDEX logs_ended ON playback_logs(ended_at,started_at,id);
CREATE TABLE playback_metrics (
 id TEXT PRIMARY KEY NOT NULL, user_id TEXT NOT NULL, media_id TEXT NOT NULL, tier INTEGER NOT NULL DEFAULT 0,
 engine TEXT, ttff_ms INTEGER, rebuffer_ms INTEGER NOT NULL DEFAULT 0, rebuffer_count INTEGER NOT NULL DEFAULT 0,
 seek_count INTEGER NOT NULL DEFAULT 0, dropped_frames INTEGER, total_frames INTEGER, watched_ms INTEGER NOT NULL DEFAULT 0, recorded_at INTEGER NOT NULL
);
CREATE INDEX metrics_recorded ON playback_metrics(recorded_at,id);

CREATE TABLE media_operations (
 operation_id TEXT PRIMARY KEY NOT NULL, kind TEXT NOT NULL CHECK(kind IN ('merge','reassign')),
 state TEXT NOT NULL CHECK(state IN ('planned','frozen','draining','applying','checking','succeeded','failed')), survivor_id TEXT NOT NULL, loser_id TEXT, plan_json TEXT NOT NULL CHECK(json_valid(plan_json)),
 phase_cursor TEXT, error TEXT, created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL
);
CREATE TABLE library_operations (
 operation_id TEXT PRIMARY KEY NOT NULL, library_id TEXT NOT NULL, kind TEXT NOT NULL CHECK(kind IN ('roots','locale','default_locale','integrity','scrape')),
 state TEXT NOT NULL CHECK(state IN ('planned','frozen','draining','applying','checking','succeeded','failed')), expected_revision INTEGER NOT NULL, plan_json TEXT NOT NULL CHECK(json_valid(plan_json)),
 cursor_json TEXT, error TEXT, created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL,
 resource_key TEXT CHECK(kind<>'scrape' OR (resource_key IS NOT NULL AND length(resource_key)>0))
);
CREATE UNIQUE INDEX nfo_export_active_path ON library_operations(resource_key)
 WHERE kind='scrape' AND state NOT IN ('succeeded','failed');
CREATE INDEX nfo_export_pending_age ON library_operations(updated_at_ms,operation_id)
 WHERE kind='scrape' AND state NOT IN ('succeeded','failed');
CREATE INDEX library_operation_dispatch ON library_operations(state,updated_at_ms,operation_id);
-- Both write guards must seek only unfinished Integrity owners, including failed work.
CREATE INDEX library_integrity_owner ON library_operations(library_id)
 WHERE kind='integrity' AND state<>'succeeded';
-- Browse paging (library_query/items/page.rs) and item detail
-- (library_query/details/mod.rs) resolve the latest integrity operation of one
-- Library. Without this index the plan dispatches by state and sorts the matches.
CREATE INDEX operations_library_kind ON library_operations(library_id,kind,updated_at_ms DESC);
CREATE TABLE library_query_count_rebuild (
 operation_id TEXT NOT NULL REFERENCES library_operations(operation_id) ON DELETE CASCADE,
 surface TEXT NOT NULL, dimension TEXT NOT NULL, value TEXT NOT NULL,
 member_count INTEGER NOT NULL CHECK(member_count>=0),
 PRIMARY KEY(operation_id,surface,dimension,value)
);
CREATE TABLE library_integrity_rows (
 operation_id TEXT NOT NULL REFERENCES library_operations(operation_id) ON DELETE CASCADE,
 media_id TEXT NOT NULL REFERENCES media(media_id),
 surface TEXT NOT NULL CHECK(surface IN ('card','unit','user','continue','web_term','protocol_term','person','entity','member')),
 user_id TEXT NOT NULL DEFAULT '', season INTEGER NOT NULL DEFAULT -1, episode INTEGER NOT NULL DEFAULT -1,
 key_a TEXT NOT NULL DEFAULT '', key_b TEXT NOT NULL DEFAULT '', key_c TEXT NOT NULL DEFAULT '',
 row_json TEXT NOT NULL CHECK(json_valid(row_json) AND json_type(row_json)='object'),
 PRIMARY KEY(operation_id,media_id,surface,user_id,season,episode,key_a,key_b,key_c),
 CHECK((surface IN ('user','continue') AND user_id<>'') OR (surface NOT IN ('user','continue') AND user_id='')),
 CHECK((surface IN ('unit','continue') AND ((season=-1 AND episode=-1) OR (season>=0 AND episode>=0))) OR (surface NOT IN ('unit','continue') AND season=-1 AND episode=-1)),
 CHECK(surface NOT IN ('card','unit','user','continue') OR (key_a='' AND key_b='' AND key_c='')),
 CHECK(surface NOT IN ('web_term','protocol_term','entity') OR key_c='')
) WITHOUT ROWID;
CREATE INDEX integrity_rows_media ON library_integrity_rows(media_id);
CREATE TABLE library_removals (
 operation_id TEXT PRIMARY KEY NOT NULL, library_id TEXT NOT NULL UNIQUE, state TEXT NOT NULL,
 config_revision INTEGER NOT NULL, snapshot_cursor TEXT NOT NULL DEFAULT '', snapshot_done INTEGER NOT NULL DEFAULT 0, total_files INTEGER NOT NULL DEFAULT 0,
 error TEXT, created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL
);
CREATE TABLE library_removal_roots (operation_id TEXT NOT NULL REFERENCES library_removals(operation_id),path TEXT NOT NULL,PRIMARY KEY(operation_id,path));
CREATE TABLE library_removal_files (
 operation_id TEXT NOT NULL REFERENCES library_removals(operation_id), file_id TEXT NOT NULL,
 root_id TEXT NOT NULL, path_key TEXT NOT NULL, display_path TEXT NOT NULL, media_id TEXT NOT NULL,
 file_revision INTEGER NOT NULL, source_version TEXT NOT NULL, units_json TEXT NOT NULL CHECK(json_valid(units_json)),
 PRIMARY KEY(operation_id,file_id)
);
CREATE INDEX playback_session_file ON playback_sessions(file_id,user_id,device_id);
-- Reidentification changes Library ownership before the separate Subscribe database
-- can revalidate coverage. Keep the original coordinates until that repair commits.
CREATE TABLE pending_subscribe_coverage_reviews (
 review_id INTEGER PRIMARY KEY AUTOINCREMENT,
 file_id TEXT NOT NULL, file_revision INTEGER NOT NULL,
 media_id TEXT NOT NULL, library_id TEXT NOT NULL,
 path TEXT NOT NULL, season INTEGER NOT NULL, episode INTEGER NOT NULL,
 exclude_saved_path INTEGER NOT NULL DEFAULT 1 CHECK(exclude_saved_path IN (0,1)),
 generation INTEGER NOT NULL DEFAULT 1,
 ready_at_ms INTEGER NOT NULL DEFAULT 0,
 UNIQUE(file_id,file_revision,media_id,library_id,path,season,episode),
 CHECK((season=-1 AND episode=-1) OR (season>=0 AND episode>=0))
);
CREATE INDEX subscribe_coverage_review_ready ON pending_subscribe_coverage_reviews(ready_at_ms,review_id);
CREATE INDEX subscribe_coverage_review_scope ON pending_subscribe_coverage_reviews(media_id,library_id,path,season,episode);
CREATE TABLE pending_default_library_reviews (
 kind TEXT PRIMARY KEY, generation TEXT NOT NULL,
 target_library_id TEXT NOT NULL, after_id TEXT,
 scan_finished INTEGER NOT NULL DEFAULT 0 CHECK(scan_finished IN (0,1))
);
CREATE TABLE default_library_review_retries (
 kind TEXT NOT NULL, generation TEXT NOT NULL,
 subscribe_id TEXT NOT NULL, retry_at_ms INTEGER NOT NULL,
 PRIMARY KEY(kind,generation,subscribe_id)
);
CREATE INDEX default_library_review_retries_due ON default_library_review_retries(kind,generation,retry_at_ms,subscribe_id);
CREATE TABLE pending_root_ownership_reviews (
 kind TEXT NOT NULL, root_key TEXT NOT NULL, root_path TEXT NOT NULL,
 generation TEXT NOT NULL, after_id TEXT,
 scan_finished INTEGER NOT NULL DEFAULT 0 CHECK(scan_finished IN (0,1)),
 PRIMARY KEY(kind,root_key)
);
CREATE TABLE root_ownership_review_retries (
 kind TEXT NOT NULL, root_key TEXT NOT NULL, generation TEXT NOT NULL,
 subscribe_id TEXT NOT NULL, retry_at_ms INTEGER NOT NULL,
 PRIMARY KEY(kind,root_key,generation,subscribe_id)
);
CREATE INDEX root_ownership_review_retries_due ON root_ownership_review_retries(kind,root_key,generation,retry_at_ms,subscribe_id);
CREATE TABLE pending_path_registration_reviews (
 path_key TEXT PRIMARY KEY NOT NULL,
 path TEXT NOT NULL,
 generation INTEGER NOT NULL DEFAULT 1,
 ready_at_ms INTEGER NOT NULL DEFAULT 0,
 published_coverage_json TEXT CHECK(published_coverage_json IS NULL OR json_valid(published_coverage_json))
);
CREATE INDEX path_registration_review_ready ON pending_path_registration_reviews(ready_at_ms,path_key);
CREATE INDEX path_registration_review_media
 ON pending_path_registration_reviews(json_extract(published_coverage_json,'$.media_id'),path_key)
 WHERE published_coverage_json IS NOT NULL;
CREATE TABLE pending_file_deletions (
 path TEXT PRIMARY KEY NOT NULL,
 path_key TEXT NOT NULL,
 deletion_id TEXT NOT NULL,
 reason TEXT NOT NULL,
 scope TEXT NOT NULL CHECK(scope IN ('media_with_leftovers','exact_path')),
 attempts INTEGER NOT NULL DEFAULT 0,
 next_retry_at INTEGER NOT NULL DEFAULT 0,
 last_error TEXT,
 file_id TEXT,
 library_id TEXT,
 file_size INTEGER,
 file_device INTEGER,
 file_inode INTEGER,
 file_mtime_ns INTEGER,
 require_target_path TEXT,
 require_target_size INTEGER,
 require_target_device INTEGER,
 require_target_inode INTEGER,
 require_target_mtime_ns INTEGER,
 require_target_revision INTEGER,
 require_target_source_version TEXT,
 companion_file_id TEXT,
 wait_for_playback_file_id TEXT,
 CHECK((require_target_revision IS NULL) = (require_target_source_version IS NULL))
);
CREATE TABLE pending_strm_transitions (
 transition_id TEXT PRIMARY KEY NOT NULL,
 library_id TEXT NOT NULL,
 root_id TEXT NOT NULL,
 config_revision INTEGER NOT NULL,
 file_id TEXT NOT NULL UNIQUE,
 expected_revision INTEGER NOT NULL,
 expected_source_version TEXT NOT NULL,
 old_path TEXT NOT NULL,
 old_path_key TEXT NOT NULL,
 old_source_digest TEXT,
 old_size INTEGER NOT NULL,
 old_device INTEGER NOT NULL,
 old_inode INTEGER NOT NULL,
 old_mtime_ns INTEGER NOT NULL,
 temp_path TEXT NOT NULL DEFAULT '',
 strm_path TEXT NOT NULL,
 strm_path_key TEXT NOT NULL,
 strm_size INTEGER NOT NULL,
 strm_device INTEGER NOT NULL,
 strm_inode INTEGER NOT NULL,
 strm_mtime_ns INTEGER NOT NULL,
 strm_source_version TEXT NOT NULL,
 strm_content_digest TEXT,
 delete_local INTEGER NOT NULL CHECK(delete_local IN (0,1)),
 phase TEXT NOT NULL CHECK(phase IN ('staged','committed')),
 committed_revision INTEGER,
 action_plugin_id TEXT,
 action_id TEXT,
 action_relative_path TEXT,
 created_at_ms INTEGER NOT NULL
);
CREATE INDEX pending_strm_transitions_old_path_key
 ON pending_strm_transitions(old_path_key);
CREATE INDEX pending_strm_transitions_strm_path_key
 ON pending_strm_transitions(strm_path_key);
CREATE TABLE pending_plugin_action_receipts (
 plugin_id TEXT NOT NULL,
 action_id TEXT NOT NULL,
 action_kind TEXT NOT NULL,
 library_id TEXT,
 root_id TEXT,
 relative_path TEXT,
 outcome TEXT NOT NULL,
 detail TEXT,
 created_at_ms INTEGER NOT NULL,
 PRIMARY KEY(plugin_id, action_id)
);
CREATE TABLE pending_strm_fact_rewrites (
 transition_id TEXT PRIMARY KEY NOT NULL,
 media_id TEXT NOT NULL,
 file_id TEXT NOT NULL,
 target_revision INTEGER NOT NULL,
 target_source_version TEXT NOT NULL,
 old_path TEXT NOT NULL,
 strm_path TEXT NOT NULL,
 deletion_id TEXT,
 next_retry_at_ms INTEGER NOT NULL DEFAULT 0,
 created_at_ms INTEGER NOT NULL
);
CREATE INDEX pending_strm_fact_rewrites_deletion
 ON pending_strm_fact_rewrites(deletion_id)
 WHERE deletion_id IS NOT NULL;
CREATE INDEX pending_strm_fact_rewrites_due
 ON pending_strm_fact_rewrites(next_retry_at_ms, created_at_ms, transition_id);
CREATE INDEX pending_strm_fact_rewrites_file
 ON pending_strm_fact_rewrites(file_id);
CREATE UNIQUE INDEX pending_deletions_path_key ON pending_file_deletions(path_key);
CREATE INDEX pending_deletions_library ON pending_file_deletions(library_id,path_key);
-- Store::list_due_file_deletions reads the retry window; the caller orders by
-- next_retry_at so the index supplies both the window and the order.
CREATE INDEX pending_deletions_due ON pending_file_deletions(next_retry_at);
CREATE TABLE pending_root_reassignments (kind TEXT NOT NULL, root_key TEXT NOT NULL, cursor_key TEXT NOT NULL, unidentified_cursor_key TEXT NOT NULL DEFAULT '', unidentified_cursor_id TEXT NOT NULL DEFAULT '', dispatch_order INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(kind, root_key));
CREATE INDEX root_reassignment_dispatch ON pending_root_reassignments(dispatch_order,kind,root_key);
CREATE TABLE root_reassignment_state (
 kind TEXT NOT NULL, root_key TEXT NOT NULL, operation_id TEXT NOT NULL UNIQUE,
 library_id TEXT NOT NULL REFERENCES libraries(library_id) ON DELETE CASCADE, config_revision INTEGER NOT NULL, state TEXT NOT NULL,
 revision INTEGER NOT NULL, error TEXT, updated_at_ms INTEGER NOT NULL,
 PRIMARY KEY(kind,root_key)
);
CREATE INDEX root_reassignment_library ON root_reassignment_state(library_id,root_key);

CREATE TABLE pending_file_renames (
 rename_id TEXT PRIMARY KEY NOT NULL,
 file_id TEXT NOT NULL,
 from_path TEXT NOT NULL,
 from_path_key TEXT NOT NULL,
 to_path TEXT NOT NULL,
 to_path_key TEXT NOT NULL,
 expected_revision INTEGER NOT NULL,
 expected_source_version TEXT NOT NULL,
 from_library_id TEXT NOT NULL,
 from_root_id TEXT NOT NULL,
 to_library_id TEXT NOT NULL,
 to_root_id TEXT NOT NULL,
 sidecars_json TEXT NOT NULL DEFAULT '[]' CHECK(json_valid(sidecars_json)),
 phase TEXT NOT NULL CHECK(phase IN ('planned','disk_applied','library_published','references_applied','failed')),
 last_completed_phase TEXT CHECK(last_completed_phase IN ('planned','disk_applied','library_published','references_applied')),
 source_size INTEGER NOT NULL,
 source_device INTEGER NOT NULL,
 source_inode INTEGER NOT NULL,
 source_mtime_ns INTEGER NOT NULL,
 source_digest TEXT,
 dest_size INTEGER,
 dest_device INTEGER,
 dest_inode INTEGER,
 dest_mtime_ns INTEGER,
 from_config_revision INTEGER NOT NULL,
 to_config_revision INTEGER NOT NULL,
 attempts INTEGER NOT NULL DEFAULT 0,
 next_retry_at INTEGER NOT NULL DEFAULT 0,
 last_error TEXT,
 created_at_ms INTEGER NOT NULL,
 updated_at_ms INTEGER NOT NULL,
 CHECK((dest_device IS NULL) = (dest_inode IS NULL))
);
CREATE INDEX pending_file_renames_due ON pending_file_renames(next_retry_at, created_at_ms, rename_id) WHERE phase <> 'failed';
CREATE INDEX pending_file_renames_file ON pending_file_renames(file_id);
CREATE UNIQUE INDEX pending_file_renames_active_file ON pending_file_renames(file_id) WHERE phase <> 'failed';
CREATE UNIQUE INDEX pending_file_renames_active_to ON pending_file_renames(to_path_key) WHERE phase <> 'failed';
CREATE INDEX pending_file_renames_active_from ON pending_file_renames(from_path_key) WHERE phase <> 'failed';
CREATE TABLE scrape_sidecars (file_id TEXT NOT NULL REFERENCES library_files(file_id) ON DELETE CASCADE,kind TEXT NOT NULL,path TEXT NOT NULL,path_key TEXT NOT NULL,PRIMARY KEY(file_id,kind));
CREATE INDEX scrape_sidecars_path_key ON scrape_sidecars(path_key,file_id);
CREATE TABLE unidentified (unidentified_id TEXT NOT NULL,library_id TEXT NOT NULL,root_id TEXT NOT NULL,path TEXT NOT NULL,path_key TEXT NOT NULL,confidence TEXT NOT NULL,revision INTEGER NOT NULL DEFAULT 1,PRIMARY KEY(library_id,path_key),FOREIGN KEY(root_id,library_id) REFERENCES library_roots(root_id,library_id));
CREATE UNIQUE INDEX unidentified_identity ON unidentified(unidentified_id);
CREATE INDEX unidentified_path_seek ON unidentified(path_key,unidentified_id);
CREATE INDEX unidentified_root ON unidentified(root_id,library_id);
CREATE TABLE scan_operations (
 id TEXT PRIMARY KEY NOT NULL,library_id TEXT NOT NULL,scope_signature TEXT NOT NULL,status TEXT NOT NULL,generation INTEGER NOT NULL,
 created_at_ms INTEGER NOT NULL,report_json TEXT NOT NULL DEFAULT '{}',targets_json TEXT NOT NULL DEFAULT '[]',
 scope_kind TEXT NOT NULL DEFAULT 'full' CHECK(scope_kind IN ('full','targeted')),dirty_rev INTEGER NOT NULL DEFAULT 0,consumed_rev INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX scan_library_status ON scan_operations(library_id,status);
CREATE TABLE plugin_scan_acceptances (
 plugin_id TEXT NOT NULL,
 action_id TEXT NOT NULL,
 library_id TEXT NOT NULL,
 target_digest TEXT NOT NULL,
 scan_operation_id TEXT NOT NULL,
 created_at_ms INTEGER NOT NULL,
 PRIMARY KEY(plugin_id,action_id,library_id)
);
CREATE TABLE plugin_refresh_actions (
 plugin_id TEXT NOT NULL,
 action_id TEXT NOT NULL,
 request_digest TEXT NOT NULL,
 outcome TEXT NOT NULL CHECK(outcome IN ('applied','rejected')),
 detail TEXT,
 primary_library_id TEXT,
 library_ids_json TEXT NOT NULL CHECK(json_valid(library_ids_json) AND json_type(library_ids_json)='array'),
 created_at_ms INTEGER NOT NULL,
 PRIMARY KEY(plugin_id,action_id)
);
CREATE TABLE scan_seen (operation_id TEXT NOT NULL,path TEXT NOT NULL,path_key TEXT NOT NULL,mtime_ms INTEGER NOT NULL DEFAULT 0,file_size INTEGER NOT NULL DEFAULT 0,content_digest TEXT,PRIMARY KEY(operation_id,path_key));
CREATE TABLE probe_jobs (
 id TEXT PRIMARY KEY NOT NULL,kind TEXT NOT NULL,media_id TEXT NOT NULL,season INTEGER,scope_key TEXT NOT NULL,status TEXT NOT NULL,
 total INTEGER NOT NULL,completed INTEGER NOT NULL DEFAULT 0,succeeded INTEGER NOT NULL DEFAULT 0,failed INTEGER NOT NULL DEFAULT 0,partial INTEGER NOT NULL DEFAULT 0,error TEXT,
 created_at_ms INTEGER NOT NULL,started_at_ms INTEGER,finished_at_ms INTEGER,analysis_policy_key TEXT,sampling_mode TEXT,explicit_metadata_retry INTEGER NOT NULL DEFAULT 0,explicit_fingerprint_retry INTEGER NOT NULL DEFAULT 0
);
CREATE UNIQUE INDEX probe_active_scope ON probe_jobs(scope_key) WHERE status IN ('queued','running');
CREATE INDEX probe_media_created ON probe_jobs(media_id,created_at_ms DESC);
CREATE INDEX probe_terminal ON probe_jobs(finished_at_ms,id) WHERE status IN ('succeeded','failed','cancelled');
CREATE INDEX probe_scope_terminal ON probe_jobs(scope_key,finished_at_ms DESC,id DESC) WHERE status IN ('succeeded','failed','cancelled');
CREATE TABLE probe_job_units (
 job_id TEXT NOT NULL REFERENCES probe_jobs(id) ON DELETE CASCADE,file_id TEXT NOT NULL,kind TEXT NOT NULL,
 force_fingerprint INTEGER NOT NULL DEFAULT 0,reuse_fingerprint_cache INTEGER NOT NULL DEFAULT 0,overwrite_markers INTEGER NOT NULL DEFAULT 0,
 status TEXT NOT NULL,error TEXT,reuse_media_info_cache INTEGER NOT NULL DEFAULT 0,stage TEXT NOT NULL DEFAULT 'metadata',
 file_revision INTEGER,source_version TEXT,
 sampling_plan_json TEXT,detection_outcome_json TEXT,
 analysis_context_json TEXT CHECK(analysis_context_json IS NULL OR json_valid(analysis_context_json)),
 reference_audio_json TEXT CHECK(reference_audio_json IS NULL OR json_valid(reference_audio_json)),
 analysis_claim_token TEXT,analysis_refresh_json TEXT,
 PRIMARY KEY(job_id,file_id)
);
CREATE INDEX probe_unit_file ON probe_job_units(file_id,job_id);
CREATE INDEX probe_unit_file_version ON probe_job_units(file_id,file_revision,source_version);
CREATE UNIQUE INDEX probe_unit_active ON probe_job_units(file_id) WHERE status IN ('queued','running');
CREATE INDEX probe_unit_dispatch ON probe_job_units(stage,status,job_id) WHERE status='queued';
CREATE INDEX probe_unit_status ON probe_job_units(job_id,status);
CREATE INDEX probe_analysis_season ON probe_job_units(
 json_extract(analysis_context_json,'$.media_id'),json_extract(analysis_context_json,'$.season'),job_id,file_id
) WHERE stage='analysis' AND status='queued';
CREATE TABLE file_probe_obligations (file_id TEXT PRIMARY KEY NOT NULL REFERENCES library_files(file_id) ON DELETE CASCADE,created_at_ms INTEGER NOT NULL,reason TEXT NOT NULL,fingerprint_cancelled INTEGER NOT NULL DEFAULT 0 CHECK(fingerprint_cancelled IN (0,1)));
CREATE INDEX probe_obligation_dispatch ON file_probe_obligations(created_at_ms,file_id);
CREATE TABLE auto_fingerprint_obligations (
    file_id TEXT PRIMARY KEY NOT NULL REFERENCES library_files(file_id) ON DELETE CASCADE,
    token TEXT NOT NULL,
    file_revision INTEGER NOT NULL,
    source_version TEXT NOT NULL,
    next_retry_at_ms INTEGER NOT NULL
);
CREATE INDEX auto_fingerprint_obligation_due ON auto_fingerprint_obligations(next_retry_at_ms,file_id);

CREATE TABLE auto_fingerprint_backfills (
    library_id TEXT PRIMARY KEY NOT NULL REFERENCES libraries(library_id) ON DELETE CASCADE,
    generation TEXT NOT NULL,
    config_revision INTEGER,
    after_file_id TEXT
);
CREATE TABLE auto_fingerprint_backfill_exclusions (
    library_id TEXT NOT NULL REFERENCES auto_fingerprint_backfills(library_id) ON DELETE CASCADE,
    file_id TEXT NOT NULL REFERENCES library_files(file_id) ON DELETE CASCADE,
    PRIMARY KEY (library_id,file_id)
);
CREATE INDEX auto_fingerprint_backfill_exclusion_file ON auto_fingerprint_backfill_exclusions(file_id);
CREATE TABLE probe_stage_state (file_id TEXT NOT NULL,context_key TEXT NOT NULL,stage TEXT NOT NULL,status TEXT NOT NULL,failure_count INTEGER NOT NULL DEFAULT 0,next_retry_at_ms INTEGER,error_kind TEXT,error TEXT,active_job_id TEXT,dispatched_until_ms INTEGER,dispatch_claim_token TEXT,updated_at_ms INTEGER NOT NULL,retry_fingerprint INTEGER NOT NULL DEFAULT 0 CHECK(retry_fingerprint IN (0,1)),retry_target_json TEXT CHECK(retry_target_json IS NULL OR json_valid(retry_target_json)),PRIMARY KEY(file_id,context_key,stage));
CREATE INDEX probe_stage_active_job ON probe_stage_state(active_job_id) WHERE active_job_id IS NOT NULL;
CREATE INDEX probe_retry ON probe_stage_state(next_retry_at_ms,file_id,context_key,stage) WHERE status='failed' AND next_retry_at_ms IS NOT NULL AND active_job_id IS NULL;
CREATE TABLE probe_season_comparison_history (media_id TEXT NOT NULL,season INTEGER NOT NULL,comparison_digest TEXT NOT NULL,published_at_ms INTEGER NOT NULL,PRIMARY KEY(media_id,season));
CREATE TABLE chapter_frame_tasks (
 id TEXT PRIMARY KEY NOT NULL, file_id TEXT NOT NULL, source_version TEXT NOT NULL,
 targets_json TEXT NOT NULL CHECK(json_valid(targets_json)), targets_hash TEXT NOT NULL,
 generation TEXT NOT NULL, attempt INTEGER NOT NULL DEFAULT 0 CHECK(attempt>=0),
 results_json TEXT NOT NULL CHECK(json_valid(results_json)),
 status TEXT NOT NULL CHECK(status IN ('queued','running','completed','partial','failed','cancelled','superseded')),
 created_at_ms INTEGER NOT NULL, started_at_ms INTEGER, finished_at_ms INTEGER
);
CREATE INDEX chapter_dispatch ON chapter_frame_tasks(status,created_at_ms,id);
CREATE UNIQUE INDEX chapter_current_file ON chapter_frame_tasks(file_id) WHERE status NOT IN ('cancelled','superseded');
CREATE INDEX chapter_history_identity ON chapter_frame_tasks(file_id,generation,created_at_ms,id);
CREATE TABLE fingerprint_cache (file_id TEXT PRIMARY KEY NOT NULL,cache_key TEXT NOT NULL,algorithm_version INTEGER NOT NULL,sample_duration_secs INTEGER NOT NULL,media_duration_ms INTEGER,intro_json TEXT NOT NULL,outro_json TEXT,captured_at_ms INTEGER NOT NULL);
CREATE TABLE file_markers (file_id TEXT NOT NULL REFERENCES library_files(file_id) ON DELETE CASCADE,file_revision INTEGER NOT NULL,source_version TEXT NOT NULL,season INTEGER NOT NULL,episode INTEGER NOT NULL,intro_start_ms INTEGER,intro_end_ms INTEGER,outro_start_ms INTEGER,outro_end_ms INTEGER,source TEXT NOT NULL,locked INTEGER NOT NULL DEFAULT 0,updated_at INTEGER NOT NULL,PRIMARY KEY(file_id,season,episode));
CREATE TABLE fingerprint_samples (sample_id TEXT PRIMARY KEY NOT NULL,file_id TEXT NOT NULL,source_version TEXT NOT NULL,capture_profile_key TEXT NOT NULL,kind TEXT NOT NULL,window_start_ms INTEGER NOT NULL,window_end_ms INTEGER NOT NULL,pcm_duration_ms INTEGER,fingerprint_json TEXT NOT NULL,captured_job_id TEXT NOT NULL,captured_at_ms INTEGER NOT NULL,metrics_json TEXT NOT NULL,UNIQUE(file_id,source_version,capture_profile_key,kind,window_start_ms,window_end_ms));
CREATE INDEX sample_lookup ON fingerprint_samples(file_id,kind,source_version,capture_profile_key);
CREATE INDEX sample_job ON fingerprint_samples(captured_job_id);
CREATE TABLE fingerprint_season_models (model_id TEXT PRIMARY KEY NOT NULL,media_id TEXT NOT NULL,season INTEGER NOT NULL,kind TEXT NOT NULL,model_version INTEGER NOT NULL,membership_key TEXT NOT NULL,policy_key TEXT NOT NULL,model_json TEXT NOT NULL,created_at_ms INTEGER NOT NULL);
CREATE INDEX season_model_lookup ON fingerprint_season_models(media_id,season,kind,policy_key,model_id);
CREATE TABLE fingerprint_model_members (model_id TEXT NOT NULL REFERENCES fingerprint_season_models(model_id) ON DELETE CASCADE,sample_id TEXT NOT NULL,file_id TEXT NOT NULL,source_version TEXT NOT NULL,PRIMARY KEY(model_id,sample_id));
CREATE INDEX model_file ON fingerprint_model_members(file_id);
CREATE TABLE fingerprint_attempts (attempt_id TEXT PRIMARY KEY NOT NULL,job_id TEXT NOT NULL,file_id TEXT NOT NULL,kind TEXT NOT NULL,window_start_ms INTEGER NOT NULL,window_end_ms INTEGER NOT NULL,phase TEXT NOT NULL,started_at_ms INTEGER NOT NULL,finished_at_ms INTEGER,status TEXT NOT NULL,error_kind TEXT,metrics_json TEXT NOT NULL);
CREATE INDEX attempt_job_file ON fingerprint_attempts(job_id,file_id);

-- File cleanup and reassignment must seek one file instead of scanning all history.
CREATE INDEX attempts_file ON fingerprint_attempts(file_id);
CREATE INDEX session_ids_live_file ON playback_session_ids(file_id) WHERE state <> 'closed';
-- Terminal predicates match the owning state machines; live/retryable work stays outside.
CREATE INDEX media_operations_terminal_age ON media_operations(updated_at_ms,operation_id)
 WHERE state = 'succeeded';
CREATE INDEX library_operations_terminal_age ON library_operations(updated_at_ms,operation_id)
 WHERE state = 'succeeded' OR (state = 'failed' AND kind NOT IN ('roots','locale','integrity','default_locale'));
CREATE INDEX scan_operations_terminal_age ON scan_operations(created_at_ms,id)
 WHERE status IN ('completed','partial','cancelled','failed');

-- Display-preserving entity memberships and grouped overlap correction.
CREATE TABLE library_protocol_entities (
 library_id TEXT NOT NULL,media_id TEXT NOT NULL,entity_kind TEXT NOT NULL CHECK(entity_kind IN ('genre','studio')),
 name TEXT NOT NULL,name_key TEXT NOT NULL,wire_id TEXT NOT NULL,poster_file_id TEXT,
 PRIMARY KEY(library_id,media_id,entity_kind,name),
 FOREIGN KEY(library_id,media_id) REFERENCES library_items(library_id,media_id) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE INDEX protocol_entities_name ON library_protocol_entities(entity_kind,name_key,poster_file_id DESC,library_id,media_id,name);
CREATE INDEX protocol_entities_wire ON library_protocol_entities(entity_kind,wire_id,poster_file_id DESC,library_id,media_id,name);
CREATE INDEX protocol_entities_media ON library_protocol_entities(media_id,entity_kind,name,library_id);
CREATE TABLE protocol_entity_overlap_counts (
 entity_kind TEXT NOT NULL,name TEXT NOT NULL,owner_libraries_json TEXT NOT NULL CHECK(json_valid(owner_libraries_json)),
 member_count INTEGER NOT NULL CHECK(member_count>0),PRIMARY KEY(entity_kind,name,owner_libraries_json)
) WITHOUT ROWID;
CREATE INDEX protocol_people_name ON library_protocol_people(name_key,image_url DESC,library_id,media_id,role,tmdb_id);
CREATE INDEX protocol_people_image_tmdb ON library_protocol_people(tmdb_id,image_url DESC,library_id,media_id);
CREATE TABLE protocol_entity_overlap_rebuild (
 operation_id TEXT NOT NULL,entity_kind TEXT NOT NULL,name TEXT NOT NULL,
 owner_libraries_json TEXT NOT NULL CHECK(json_valid(owner_libraries_json)),member_count INTEGER NOT NULL CHECK(member_count>0),
 PRIMARY KEY(operation_id,entity_kind,name,owner_libraries_json)
) WITHOUT ROWID;

CREATE INDEX playback_favorite_order ON playback_units(user_id,favorite_at DESC,media_id ASC,season DESC,episode DESC) WHERE favorite=1;
CREATE INDEX playback_favorite_winner ON playback_units(user_id,media_id,favorite_at DESC,season DESC,episode DESC) WHERE favorite=1;

-- Transfer publication validates these authorities in its own transaction.
CREATE TABLE transfer_settings (
 singleton INTEGER PRIMARY KEY CHECK(singleton=1), value TEXT NOT NULL CHECK(json_valid(value))
);
CREATE TABLE scrape_settings (
 singleton INTEGER PRIMARY KEY CHECK(singleton=1), revision INTEGER NOT NULL CHECK(revision>=0), value TEXT
);
INSERT INTO scrape_settings(singleton, revision, value) VALUES (1, 0, NULL);

CREATE TABLE subscribe_retention_fences(subscribe_id TEXT NOT NULL,generation TEXT NOT NULL,state TEXT NOT NULL CHECK(state IN ('open','closed')),PRIMARY KEY(subscribe_id,generation));
CREATE TABLE subscribe_retention(subscribe_id TEXT NOT NULL,generation TEXT NOT NULL,media_id TEXT NOT NULL REFERENCES media(media_id),PRIMARY KEY(subscribe_id,generation,media_id));
CREATE INDEX subscribe_retention_media ON subscribe_retention(media_id,subscribe_id,generation);
CREATE TABLE pending_orphan_media(media_id TEXT PRIMARY KEY REFERENCES media(media_id) ON DELETE CASCADE);

CREATE INDEX collections_deleting ON collections(id) WHERE deleting=1;
CREATE TABLE reference_recovery_cursors(kind TEXT PRIMARY KEY,cursor TEXT NOT NULL);
INSERT INTO reference_recovery_cursors VALUES('collection','');

INSERT INTO reference_recovery_cursors VALUES('orphan','');
INSERT INTO reference_recovery_cursors VALUES('probe.deferred.history','');

CREATE TABLE subscribe_compensation_receipts(generation TEXT PRIMARY KEY NOT NULL,protected INTEGER NOT NULL CHECK(protected IN (0,1)));
-- Plugin event outbox and per-subscriber delivery state (timestamps in Unix milliseconds).
CREATE TABLE plugin_event_entity_sequences(
  entity_type TEXT NOT NULL CHECK(length(entity_type)>0),
  entity_id TEXT NOT NULL CHECK(length(entity_id)>0),
  last_sequence INTEGER NOT NULL CHECK(last_sequence>0),
  PRIMARY KEY(entity_type,entity_id)
) WITHOUT ROWID;

CREATE TABLE plugin_event_outbox(
  event_id TEXT PRIMARY KEY NOT NULL CHECK(length(event_id)>0),
  schema_version INTEGER NOT NULL DEFAULT 1 CHECK(schema_version>0),
  event_domain TEXT NOT NULL CHECK(length(event_domain)>0),
  event_kind TEXT NOT NULL CHECK(length(event_kind)>0),
  entity_type TEXT NOT NULL CHECK(length(entity_type)>0),
  entity_id TEXT NOT NULL CHECK(length(entity_id)>0),
  entity_sequence INTEGER NOT NULL CHECK(entity_sequence>0),
  entity_revision INTEGER NOT NULL DEFAULT 1 CHECK(entity_revision>=0),
  cause_id TEXT NOT NULL CHECK(length(cause_id)>0),
  subject TEXT NOT NULL DEFAULT 'system' CHECK(length(subject)>0),
  site_id TEXT CHECK(site_id IS NULL OR length(site_id)>0),
  subscribe_id TEXT CHECK(subscribe_id IS NULL OR length(subscribe_id)>0),
  library_id TEXT CHECK(library_id IS NULL OR length(library_id)>0),
  handles_json TEXT NOT NULL DEFAULT '[]' CHECK(json_valid(handles_json) AND json_type(handles_json)='array'),
  payload_json TEXT NOT NULL CHECK(json_valid(payload_json) AND json_type(payload_json)='object'),
  occurred_at INTEGER NOT NULL CHECK(occurred_at>=0),
  fanout_state TEXT NOT NULL DEFAULT 'pending' CHECK(fanout_state IN ('pending','seeded')),
  created_at INTEGER NOT NULL CHECK(created_at>=0),
  UNIQUE(entity_type,entity_id,entity_sequence)
);
CREATE INDEX plugin_event_outbox_pending_fanout_idx ON plugin_event_outbox(created_at,event_id) WHERE fanout_state='pending';
CREATE INDEX plugin_event_outbox_created_idx ON plugin_event_outbox(created_at,event_id);
CREATE INDEX plugin_event_outbox_domain_created_idx ON plugin_event_outbox(event_domain,event_kind,created_at,event_id);
CREATE INDEX plugin_event_outbox_entity_created_idx ON plugin_event_outbox(entity_type,entity_id,created_at,event_id);

CREATE TABLE plugin_event_deliveries(
  event_id TEXT NOT NULL REFERENCES plugin_event_outbox(event_id) ON DELETE CASCADE,
  plugin_id TEXT NOT NULL CHECK(length(plugin_id)>0),
  entity_type TEXT NOT NULL CHECK(length(entity_type)>0),
  entity_id TEXT NOT NULL CHECK(length(entity_id)>0),
  entity_sequence INTEGER NOT NULL CHECK(entity_sequence>0),
  status TEXT NOT NULL DEFAULT 'pending' CHECK(status IN ('pending','delivering','delivered','dead_letter')),
  attempt_count INTEGER NOT NULL DEFAULT 0 CHECK(attempt_count>=0),
  next_attempt_at INTEGER NOT NULL CHECK(next_attempt_at>=0),
  claimed_at INTEGER CHECK(claimed_at IS NULL OR claimed_at>=0),
  lease_until INTEGER CHECK(lease_until IS NULL OR lease_until>=0),
  claim_nonce TEXT CHECK(claim_nonce IS NULL OR length(claim_nonce)>0),
  last_error TEXT,
  component_state_json TEXT NOT NULL DEFAULT '{}' CHECK(json_valid(component_state_json) AND json_type(component_state_json)='object'),
  delivered_at INTEGER CHECK(delivered_at IS NULL OR delivered_at>=0),
  dead_lettered_at INTEGER CHECK(dead_lettered_at IS NULL OR dead_lettered_at>=0),
  revision INTEGER NOT NULL DEFAULT 1 CHECK(revision>0),
  created_at INTEGER NOT NULL CHECK(created_at>=0),
  updated_at INTEGER NOT NULL CHECK(updated_at>=0),
  PRIMARY KEY(event_id,plugin_id),
  CHECK((status='delivering')=(claimed_at IS NOT NULL)),
  CHECK((status='delivering')=(lease_until IS NOT NULL)),
  CHECK((status='delivering')=(claim_nonce IS NOT NULL)),
  CHECK(status!='delivering' OR (attempt_count>0 AND lease_until>=claimed_at)),
  CHECK((status='delivered')=(delivered_at IS NOT NULL)),
  CHECK((status='dead_letter')=(dead_lettered_at IS NOT NULL)),
  CHECK(status!='dead_letter' OR (last_error IS NOT NULL AND length(last_error)>0))
);
CREATE INDEX plugin_event_deliveries_due_idx ON plugin_event_deliveries(next_attempt_at,event_id,plugin_id) WHERE status='pending';
CREATE INDEX plugin_event_deliveries_lease_idx ON plugin_event_deliveries(lease_until,event_id,plugin_id) WHERE status='delivering';
CREATE INDEX plugin_event_deliveries_entity_order_idx ON plugin_event_deliveries(plugin_id,entity_type,entity_id,entity_sequence) WHERE status IN ('pending','delivering');
CREATE INDEX plugin_event_deliveries_dead_letter_idx ON plugin_event_deliveries(dead_lettered_at DESC,event_id,plugin_id) WHERE status='dead_letter';
CREATE INDEX plugin_event_deliveries_plugin_status_idx ON plugin_event_deliveries(plugin_id,status,updated_at DESC,event_id);
