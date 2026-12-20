pub mod airing_refresh;
pub mod anilist;
pub mod anime_relations;
pub mod anisearch;
pub mod calendar;
pub mod crypto;
pub mod download_client;
pub(crate) mod edition_review;
pub mod episode_mapping;
pub mod external_sync;
pub mod folder_cleanup;
pub mod franchise_files;
pub mod http_body;
pub mod indexer_catalog;
pub mod indexers;
pub mod jikan;
pub mod kitsu;
pub mod language_preferences;
pub mod library_guard;
pub mod library_move;
pub mod mal;
pub mod media;
pub mod media_info;
pub mod media_requirements;
pub mod migration_preview;
pub mod nyaa;
pub mod oauth_state;
pub mod paths;
pub mod sanitize;
pub mod scoring;

pub mod jellyfin;
pub mod jellyfin_view;

pub mod auto_expand;
pub mod auto_search;
pub mod backup;
pub mod grab_commit;
pub mod grab_sweep;
pub mod interactive_search_cache;
pub mod library_link;
pub mod logger;
pub mod manual_import;
pub mod progress;
pub mod quality;
pub mod relative_time;
pub mod shutdown;
pub mod task_registry;

pub mod rss;

pub mod monitoring;

pub mod metadata_sync;
pub mod misgrab;
pub(crate) mod receive_only;
pub(crate) mod receive_only_client;
pub mod recent_episodes;
pub mod redownload;

pub mod artwork;

pub mod html;

pub mod naming;
pub mod nfo;
pub mod notifications;
pub mod post_processing;
pub mod recycle;

pub mod anibridge;
pub mod release_numbering;
pub mod torrent_file;
pub mod upgrade;
pub(crate) mod usenet_mirror;

pub mod custom_formats;
pub mod seadex;

// Classification pipeline (Phase 1a foundations).
pub mod source;
pub mod source_description;
pub mod source_dir;
pub mod source_ffprobe;
pub mod source_filename;
pub mod source_groups;
pub mod source_numbering;
pub(crate) mod source_numbering_grab;
pub mod source_temporal;

pub mod user_score;

pub mod release_availability;
pub mod release_follows;
pub mod reviewed_pack;

pub mod seed_policy;
