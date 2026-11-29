//! On-demand supplemental metadata from the aniSearch Database API.
//! This data does not enter the metadata or acquisition pipelines.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::{StatusCode, header::RETRY_AFTER};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt as _;
use tokio::sync::Mutex;

use super::{http_body, paths};

const API_BASE: &str = "https://api.anisearch.com/v1/anime";
const USER_AGENT: &str = concat!(
    "Ryokan-OVA/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/MajorSchloch/Ryokan-OVA)"
);
const MAPPING_FILE: &str = "myanimelist.json";
const LIMITS_FILE: &str = "request-limits.json";
const EXPORT_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const DETAIL_INTERVAL: Duration = Duration::from_secs(10);
const RESERVATION_WRITE_GRACE_SECS: u64 = 1;
const DETAIL_TTL: Duration = Duration::from_secs(12 * 60 * 60);
const DETAIL_BODY_CAP: usize = 1024 * 1024;
const LIMITS_FILE_CAP: usize = 4096;
const DETAIL_CACHE_CAP: usize = 128;
const MAX_RELATIONS: usize = 30;
const MAX_LOCALES: usize = 12;

static PROVIDER: OnceLock<Provider> = OnceLock::new();

#[derive(Clone, Debug)]
pub struct AnimeMetadata {
    pub id: u64,
    pub url: String,
    pub title: Option<String>,
    pub origin: Option<String>,
    pub episodes: Option<u32>,
    pub aired_from: Option<String>,
    pub aired_to: Option<String>,
    pub locales: Vec<LocalizedRelease>,
    pub relations: Vec<Relation>,
    pub branch_relations: BranchRelations,
}

#[derive(Clone, Debug)]
pub struct LocalizedRelease {
    pub language: String,
    pub title: Option<String>,
    pub published_from: Option<String>,
    pub published_to: Option<String>,
    pub dubbed: Option<bool>,
}

#[derive(Clone, Debug)]
pub struct Relation {
    pub related_id: u64,
    pub kind: String,
    pub url: String,
}

#[derive(Clone, Debug, Default)]
pub struct BranchRelations {
    pub side_stories: Vec<Relation>,
    pub shared_universe: Vec<Relation>,
}

impl FromIterator<Relation> for BranchRelations {
    fn from_iter<T: IntoIterator<Item = Relation>>(relations: T) -> Self {
        let mut groups = Self::default();
        for relation in relations {
            let group = if relation.kind.eq_ignore_ascii_case("Side Story") {
                &mut groups.side_stories
            } else if relation.kind.eq_ignore_ascii_case("Shared Universe") {
                &mut groups.shared_universe
            } else {
                continue;
            };
            if group.len() < MAX_RELATIONS {
                group.push(relation);
            }
        }
        groups
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LookupError {
    Busy,
    Cooldown { seconds: u64 },
    Unavailable,
}

impl fmt::Display for LookupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy => f.write_str("Another aniSearch lookup is in progress."),
            Self::Cooldown { seconds } => write!(f, "Try aniSearch again in {seconds} seconds."),
            Self::Unavailable => f.write_str("aniSearch metadata is temporarily unavailable."),
        }
    }
}

/// Look up one known MAL ID. None means the provider did not confirm a unique match.
pub async fn lookup(mal_id: i64) -> Result<Option<AnimeMetadata>, LookupError> {
    let provider = PROVIDER.get_or_init(|| {
        Provider::new(
            API_BASE.to_owned(),
            paths::data_dir().join("cache/anisearch"),
        )
    });
    // Finish the cache write if the browser closes the panel during a lookup.
    tokio::spawn(provider.lookup(mal_id))
        .await
        .map_err(|_| LookupError::Unavailable)?
}

/// Resolve display labels from an already loaded export. This never starts a lookup.
pub(crate) fn related_link_ids(mal_ids: &[i64]) -> HashMap<i64, u64> {
    let Some(state) = PROVIDER
        .get()
        .and_then(|provider| provider.state.try_lock().ok())
    else {
        return HashMap::new();
    };
    let Some(snapshot) = state
        .mappings
        .as_ref()
        .filter(|snapshot| snapshot.is_fresh())
    else {
        return HashMap::new();
    };
    mal_ids
        .iter()
        .filter_map(|mal_id| snapshot.unique_id(*mal_id).map(|id| (*mal_id, id)))
        .collect()
}

type IdMappings = HashMap<i64, Vec<u64>>;

struct MappingSnapshot {
    fetched_at: SystemTime,
    mappings: IdMappings,
}

impl MappingSnapshot {
    fn is_fresh(&self) -> bool {
        self.fetched_at
            .elapsed()
            .is_ok_and(|age| age < EXPORT_INTERVAL)
    }

    fn unique_id(&self, mal_id: i64) -> Option<u64> {
        match self.mappings.get(&mal_id).map(Vec::as_slice) {
            Some(&[id]) if id > 0 => Some(id),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
struct RequestLimits {
    export_after: u64,
    detail_after: u64,
    retry_after: u64,
}

#[derive(Clone, Copy)]
enum Endpoint {
    Export,
    Detail,
}

impl Endpoint {
    fn interval(self) -> Duration {
        match self {
            Self::Export => EXPORT_INTERVAL,
            Self::Detail => DETAIL_INTERVAL,
        }
    }
}

impl RequestLimits {
    fn reserve(&mut self, endpoint: Endpoint, now: u64) -> Result<(), LookupError> {
        let wait = self.wait(endpoint, now);
        if wait > 0 {
            return Err(LookupError::Cooldown { seconds: wait });
        }
        self.refresh_reservation(endpoint, now);
        Ok(())
    }

    fn endpoint_after(&self, endpoint: Endpoint) -> u64 {
        match endpoint {
            Endpoint::Export => self.export_after,
            Endpoint::Detail => self.detail_after,
        }
    }

    fn wait(&self, endpoint: Endpoint, now: u64) -> u64 {
        self.endpoint_after(endpoint)
            .max(self.retry_after)
            .saturating_sub(now)
    }

    fn refresh_reservation(&mut self, endpoint: Endpoint, now: u64) {
        // Round up to a whole second and leave time for the cache write.
        let after =
            now.saturating_add(endpoint.interval().as_secs() + 1 + RESERVATION_WRITE_GRACE_SECS);
        match endpoint {
            Endpoint::Export => self.export_after = after,
            Endpoint::Detail => self.detail_after = after,
        }
    }

    fn covers_send(&self, endpoint: Endpoint, now: u64) -> bool {
        self.endpoint_after(endpoint) >= now.saturating_add(endpoint.interval().as_secs() + 1)
    }

    fn record_retry_after(
        &mut self,
        endpoint: Endpoint,
        value: Option<&str>,
        default_delay: u64,
        now: SystemTime,
    ) -> u64 {
        let delay = value
            .and_then(|value| http_body::retry_after_seconds(value, now))
            .unwrap_or(default_delay);
        let now = unix_seconds(now);
        self.retry_after = now.saturating_add(delay).saturating_add(1);
        self.wait(endpoint, now)
    }
}

struct CachedDetail {
    id: u64,
    fetched_at: SystemTime,
    detail: Option<AnimeMetadata>,
}

#[derive(Default)]
struct State {
    mappings: Option<MappingSnapshot>,
    limits: Option<RequestLimits>,
    details: HashMap<i64, CachedDetail>,
}

struct Provider {
    base: String,
    cache_dir: PathBuf,
    http: reqwest::Client,
    state: Mutex<State>,
}

impl Provider {
    fn new(base: String, cache_dir: PathBuf) -> Self {
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("building the aniSearch client should not fail");
        Self {
            base,
            cache_dir,
            http,
            state: Mutex::new(State::default()),
        }
    }

    async fn lookup(&self, mal_id: i64) -> Result<Option<AnimeMetadata>, LookupError> {
        if mal_id <= 0 {
            return Ok(None);
        }
        let mut state = self.state.try_lock().map_err(|_| LookupError::Busy)?;
        if state.limits.is_none() {
            state.limits = Some(self.load_limits().await?);
            state.mappings = self.load_mapping().await;
        }
        if !state
            .mappings
            .as_ref()
            .is_some_and(MappingSnapshot::is_fresh)
        {
            state.mappings = Some(self.fetch_mapping(&mut state).await?);
        }
        let Some(id) = state
            .mappings
            .as_ref()
            .and_then(|snapshot| snapshot.unique_id(mal_id))
        else {
            return Ok(None);
        };
        state.details.retain(|_, cached| {
            cached
                .fetched_at
                .elapsed()
                .is_ok_and(|age| age < DETAIL_TTL)
        });
        if let Some(cached) = state.details.get(&mal_id).filter(|cached| cached.id == id) {
            return Ok(cached.detail.clone());
        }

        let result = self
            .get(&mut state, Endpoint::Detail, &format!("/{id}"))
            .await?;
        let detail = match result {
            Some(body) => {
                let response: DetailResponse = parse_json(&body)?;
                response.match_detail(id, mal_id)
            }
            None => None,
        };
        if state.details.len() >= DETAIL_CACHE_CAP
            && let Some(oldest) = state
                .details
                .iter()
                .min_by_key(|(_, cached)| cached.fetched_at)
                .map(|(id, _)| *id)
        {
            state.details.remove(&oldest);
        }
        state.details.insert(
            mal_id,
            CachedDetail {
                id,
                fetched_at: SystemTime::now(),
                detail: detail.clone(),
            },
        );
        Ok(detail)
    }

    async fn load_limits(&self) -> Result<RequestLimits, LookupError> {
        match read_cache(&self.cache_dir.join(LIMITS_FILE), LIMITS_FILE_CAP).await? {
            Some(body) => parse_json(&body),
            None => Ok(RequestLimits::default()),
        }
    }

    async fn load_mapping(&self) -> Option<MappingSnapshot> {
        let path = self.cache_dir.join(MAPPING_FILE);
        let fetched_at = tokio::fs::metadata(&path).await.ok()?.modified().ok()?;
        if fetched_at.elapsed().ok()? >= EXPORT_INTERVAL {
            return None;
        }
        let bytes = read_cache(&path, http_body::PROVIDER_BODY_CAP)
            .await
            .ok()??;
        let mappings = parse_json(&bytes).ok()?;
        Some(MappingSnapshot {
            fetched_at,
            mappings,
        })
    }

    async fn fetch_mapping(&self, state: &mut State) -> Result<MappingSnapshot, LookupError> {
        let body = self
            .get(state, Endpoint::Export, "/associated?source=myanimelist")
            .await?
            .ok_or(LookupError::Unavailable)?;
        let mappings = parse_json(&body)?;
        self.write_cache(MAPPING_FILE, body).await?;
        Ok(MappingSnapshot {
            fetched_at: SystemTime::now(),
            mappings,
        })
    }

    async fn get(
        &self,
        state: &mut State,
        endpoint: Endpoint,
        route: &str,
    ) -> Result<Option<Vec<u8>>, LookupError> {
        let limits = state.limits.get_or_insert_with(RequestLimits::default);
        let previous = *limits;
        limits.reserve(endpoint, unix_seconds(SystemTime::now()))?;
        // Preserve the request interval when a request fails or the process restarts.
        self.save_limits(*limits).await?;
        let now = unix_seconds(SystemTime::now());
        if !limits.covers_send(endpoint, now) {
            limits.refresh_reservation(endpoint, now);
            self.save_limits(*limits).await?;
            if !limits.covers_send(endpoint, unix_seconds(SystemTime::now())) {
                // The request never started. Restore the earlier deadline.
                *limits = previous;
                self.save_limits(previous).await?;
                return Err(LookupError::Unavailable);
            }
        }
        let response = self
            .http
            .get(format!("{}{route}", self.base))
            .send()
            .await
            .map_err(|_| LookupError::Unavailable)?;
        let status = response.status();
        if status == StatusCode::TOO_MANY_REQUESTS || status == StatusCode::LOCKED {
            let default_delay = if status == StatusCode::LOCKED {
                EXPORT_INTERVAL.as_secs()
            } else {
                60
            };
            let retry_after = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|value| value.to_str().ok());
            let seconds =
                limits.record_retry_after(endpoint, retry_after, default_delay, SystemTime::now());
            self.save_limits(*limits).await?;
            return Err(LookupError::Cooldown { seconds });
        }
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(LookupError::Unavailable);
        }
        let cap = match endpoint {
            Endpoint::Export => http_body::PROVIDER_BODY_CAP,
            Endpoint::Detail => DETAIL_BODY_CAP,
        };
        http_body::read_capped(response, cap)
            .await
            .map(Some)
            .map_err(|_| LookupError::Unavailable)
    }

    async fn save_limits(&self, limits: RequestLimits) -> Result<(), LookupError> {
        let bytes = serde_json::to_vec(&limits).map_err(|_| LookupError::Unavailable)?;
        self.write_cache(LIMITS_FILE, bytes).await
    }

    async fn write_cache(&self, filename: &str, bytes: Vec<u8>) -> Result<(), LookupError> {
        let directory = self.cache_dir.clone();
        let path = directory.join(filename);
        tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(&directory)?;
            let mut file = tempfile::NamedTempFile::new_in(directory)?;
            file.write_all(&bytes)?;
            file.persist(path).map(|_| ()).map_err(|err| err.error)
        })
        .await
        .map_err(|_| LookupError::Unavailable)?
        .map_err(|_| LookupError::Unavailable)
    }
}

async fn read_cache(path: &Path, cap: usize) -> Result<Option<Vec<u8>>, LookupError> {
    let file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(LookupError::Unavailable),
    };
    let mut bytes = Vec::new();
    file.take(cap as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| LookupError::Unavailable)?;
    if bytes.len() > cap {
        return Err(LookupError::Unavailable);
    }
    Ok(Some(bytes))
}

fn unix_seconds(now: SystemTime) -> u64 {
    now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn parse_json<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, LookupError> {
    serde_json::from_slice(body).map_err(|_| LookupError::Unavailable)
}

#[derive(Deserialize)]
struct DetailResponse {
    results: Vec<RawDetail>,
}

impl DetailResponse {
    fn match_detail(self, id: u64, mal_id: i64) -> Option<AnimeMetadata> {
        let [detail]: [RawDetail; 1] = self.results.try_into().ok()?;
        (detail.id == id && detail.external_ids.myanimelist == Some(mal_id))
            .then(|| detail.project())
    }
}

#[derive(Deserialize)]
struct ExternalIds {
    myanimelist: Option<i64>,
}

#[derive(Deserialize)]
struct Related {
    anime: Option<BTreeMap<u64, String>>,
}

#[derive(Deserialize)]
struct RawDetail {
    id: u64,
    external_ids: ExternalIds,
    title: Option<String>,
    origin: Option<String>,
    episodes: Option<u32>,
    aired_from: Option<String>,
    aired_to: Option<String>,
    related: Option<Related>,
    releases: Option<BTreeMap<String, RawRelease>>,
}

#[derive(Deserialize)]
struct RawRelease {
    title: Option<String>,
    published_from: Option<String>,
    published_to: Option<String>,
    dubbed: Option<String>,
}

impl RawDetail {
    fn project(self) -> AnimeMetadata {
        let mut relations = Vec::new();
        let branch_relations = self
            .related
            .and_then(|related| related.anime)
            .unwrap_or_default()
            .into_iter()
            .filter(|(id, _)| *id != 0 && *id != self.id)
            .filter_map(|(related_id, kind)| {
                Some(Relation {
                    related_id,
                    kind: display_text(Some(kind), 48)?,
                    url: entry_url(related_id),
                })
            })
            .inspect(|relation| {
                // Branch groups have independent bounds so earlier, unrelated
                // edges cannot consume their space in the Branch Map.
                if relations.len() < MAX_RELATIONS {
                    relations.push(relation.clone());
                }
            })
            .collect();
        let locales = self
            .releases
            .unwrap_or_default()
            .into_iter()
            .filter(|(locale, _)| {
                (2..=8).contains(&locale.len())
                    && locale.bytes().all(|c| c.is_ascii_lowercase() || c == b'-')
            })
            .map(|(language, release)| LocalizedRelease {
                language,
                title: display_text(release.title, 160),
                published_from: release_date(release.published_from),
                published_to: release_date(release.published_to),
                dubbed: match release.dubbed.as_deref() {
                    Some("Yes") => Some(true),
                    Some("No") => Some(false),
                    _ => None,
                },
            })
            .filter(|release| {
                release.title.is_some()
                    || release.published_from.is_some()
                    || release.published_to.is_some()
                    || release.dubbed.is_some()
            })
            .take(MAX_LOCALES)
            .collect();
        AnimeMetadata {
            id: self.id,
            url: entry_url(self.id),
            title: display_text(self.title, 160),
            origin: display_text(self.origin, 64),
            episodes: self.episodes.filter(|count| *count > 0),
            aired_from: release_date(self.aired_from),
            aired_to: release_date(self.aired_to),
            locales,
            relations,
            branch_relations,
        }
    }
}

fn entry_url(id: u64) -> String {
    format!("https://www.anisearch.com/anime/{id}")
}

fn display_text(value: Option<String>, limit: usize) -> Option<String> {
    let value: String = value?
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(limit)
        .collect();
    (!value.trim().is_empty()).then_some(value)
}

/// Zero month or day means the provider knows only the year or month.
fn release_date(date: Option<String>) -> Option<String> {
    let date = date?;
    let mut parts = date.split('-');
    let year = parts.next()?;
    let month = parts.next()?;
    let day = parts.next()?;
    if year.len() != 4
        || month.len() != 2
        || day.len() != 2
        || parts.next().is_some()
        || ![year, month, day]
            .iter()
            .all(|part| part.bytes().all(|c| c.is_ascii_digit()))
    {
        return None;
    }
    let year: i32 = year.parse().ok()?;
    let month: u32 = month.parse().ok()?;
    let day: u32 = day.parse().ok()?;
    if year == 0
        || chrono::NaiveDate::from_ymd_opt(year, month.max(1), day.max(1)).is_none()
        || (month == 0 && day != 0)
    {
        return None;
    }
    let precision = match (month, day) {
        (0, _) => 4,
        (_, 0) => 7,
        _ => 10,
    };
    Some(date[..precision].to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn mount_mappings(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/associated"))
            .and(query_param("source", "myanimelist"))
            .and(header("user-agent", USER_AGENT))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "91": [27],
                "92": [27, 28],
                "93": [29],
            })))
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn exact_match_projects_safe_display_fields_and_reuses_the_export_after_restart() {
        let server = MockServer::start().await;
        mount_mappings(&server).await;
        Mock::given(method("GET"))
            .and(path("/27"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{
                    "id": 27,
                    "url": "https://other.example/anime/27",
                    "external_ids": { "myanimelist": 91 },
                    "origin": " Japan\r\n ",
                    "episodes": 12,
                    "aired_from": "2026-04-00",
                    "aired_to": "2026-06-31",
                    "related": { "anime": {
                        "0": "Other",
                        "27": "Other",
                        "28": "Side Story"
                    } },
                    "releases": {
                        "de": { "dubbed": "Yes", "published_from": "2026-00-00" },
                        "en": { "title": "An anime", "dubbed": "Unknown" },
                        "INVALID LOCALE": { "title": "Do not render" },
                    }
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let cache = tempfile::tempdir().unwrap();
        let provider = Provider::new(server.uri(), cache.path().to_owned());

        let detail = provider.lookup(91).await.unwrap().unwrap();
        assert_eq!(detail.url, "https://www.anisearch.com/anime/27");
        assert_eq!(detail.origin.as_deref(), Some("Japan"));
        assert_eq!(detail.aired_from.as_deref(), Some("2026-04"));
        assert!(detail.aired_to.is_none());
        assert_eq!(detail.locales.len(), 2);
        assert_eq!(detail.locales[0].published_from.as_deref(), Some("2026"));
        assert_eq!(detail.locales[0].dubbed, Some(true));
        assert_eq!(detail.locales[1].dubbed, None);
        assert_eq!(detail.relations.len(), 1);
        assert_eq!(detail.relations[0].kind, "Side Story");
        assert!(provider.lookup(91).await.unwrap().is_some());
        assert!(provider.lookup(92).await.unwrap().is_none());

        let restarted = Provider::new(server.uri(), cache.path().to_owned());
        assert!(restarted.lookup(92).await.unwrap().is_none());
        assert!(matches!(
            restarted.lookup(93).await,
            Err(LookupError::Cooldown { seconds }) if seconds > 0
        ));
    }

    #[test]
    fn detail_requires_one_record_with_both_expected_ids() {
        let detail = DetailResponse {
            results: serde_json::from_value(json!([
                { "id": 27, "external_ids": { "myanimelist": 92 } }
            ]))
            .unwrap(),
        };
        assert!(detail.match_detail(27, 91).is_none());
        let detail = DetailResponse {
            results: serde_json::from_value(json!([
                { "id": 27, "external_ids": { "myanimelist": 91 } }
            ]))
            .unwrap(),
        };
        assert!(detail.match_detail(28, 91).is_none());
    }

    #[test]
    fn branch_relations_keep_later_matches_without_expanding_the_detail_list() {
        let raw_relations: BTreeMap<_, _> = (10..45)
            .map(|id| (id.to_string(), "Sequel"))
            .chain((100..135).map(|id| (id.to_string(), "Side Story")))
            .chain((200..235).map(|id| (id.to_string(), "Shared Universe")))
            .collect();
        let detail: RawDetail = serde_json::from_value(json!({
            "id": 1000,
            "external_ids": {"myanimelist": 91},
            "related": {"anime": raw_relations},
        }))
        .unwrap();
        let projected = detail.project();

        assert_eq!(projected.relations.len(), MAX_RELATIONS);
        assert!(
            projected
                .relations
                .iter()
                .all(|relation| relation.kind == "Sequel")
        );
        assert_eq!(projected.branch_relations.side_stories.len(), MAX_RELATIONS);
        assert_eq!(
            projected.branch_relations.shared_universe.len(),
            MAX_RELATIONS
        );
        assert_eq!(projected.branch_relations.side_stories[0].related_id, 100);
        assert_eq!(
            projected.branch_relations.shared_universe[0].related_id,
            200
        );
    }

    #[test]
    fn a_late_write_needs_a_fresh_reservation_before_sending() {
        let start = 1_800_000_000;
        let mut limits = RequestLimits::default();
        let endpoint = Endpoint::Detail;
        limits.reserve(endpoint, start).unwrap();
        assert!(limits.covers_send(endpoint, start + RESERVATION_WRITE_GRACE_SECS));

        let late = start + RESERVATION_WRITE_GRACE_SECS + 3;
        assert!(!limits.covers_send(endpoint, late));
        limits.refresh_reservation(endpoint, late);
        let sent = late + RESERVATION_WRITE_GRACE_SECS;
        assert!(limits.covers_send(endpoint, sent));
        assert!(limits.wait(endpoint, sent) > DETAIL_INTERVAL.as_secs());
    }

    #[test]
    fn retry_after_http_date_sets_the_deadline_from_a_fixed_epoch() {
        let epoch = 1_800_000_000;
        let now = UNIX_EPOCH + Duration::from_secs(epoch);
        let header = httpdate::fmt_http_date(now + Duration::from_secs(3600));
        let mut limits = RequestLimits::default();
        let endpoint = Endpoint::Detail;
        limits.reserve(endpoint, epoch).unwrap();

        assert_eq!(
            limits.record_retry_after(endpoint, Some(&header), 60, now),
            3601
        );
        assert_eq!(limits.wait(endpoint, epoch + 1800), 1801);
        assert_eq!(limits.wait(endpoint, epoch + 3601), 0);
    }

    #[tokio::test]
    async fn retry_after_applies_after_restart() {
        let server = MockServer::start().await;
        mount_mappings(&server).await;
        Mock::given(method("GET"))
            .and(path("/27"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "300"))
            .expect(1)
            .mount(&server)
            .await;
        let cache = tempfile::tempdir().unwrap();
        let provider = Provider::new(server.uri(), cache.path().to_owned());
        assert!(matches!(
            provider.lookup(91).await,
            Err(LookupError::Cooldown { seconds }) if seconds >= 300
        ));

        let restarted = Provider::new(server.uri(), cache.path().to_owned());
        assert!(matches!(
            restarted.lookup(93).await,
            Err(LookupError::Cooldown { seconds }) if seconds > DETAIL_INTERVAL.as_secs()
        ));
    }
}
