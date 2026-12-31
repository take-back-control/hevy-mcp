//! Thin first-party client for Hevy's public REST API.
//!
//! The API key is attached per request through [`HevyClient::with_api_key`].
//! It is sent only as the `api-key` header and omitted from every `Debug`
//! value and error message.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use reqwest::header::CONTENT_TYPE;
use reqwest::{Method, StatusCode};
use rmcp::schemars;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use thiserror::Error;
use url::Url;

const DEFAULT_PAGE: u32 = 1;
/// Page size used when a caller omits `page_size`.
pub const DEFAULT_PAGE_SIZE: u32 = 5;
/// Hevy's largest `pageSize` for workouts, events, routines, folders and body
/// measurements.
pub const MAX_STANDARD_PAGE_SIZE: u32 = 10;
/// Hevy's largest `pageSize` for exercise templates.
pub const MAX_TEMPLATE_PAGE_SIZE: u32 = 100;
/// Key under which a list result says how its paging request was adjusted.
pub const PAGINATION_NOTE_KEY: &str = "pagination_note";
const MAX_TEMPLATE_SEARCH_PAGES: u32 = 1_000;
const TEMPLATE_CACHE_TTL: Duration = Duration::from_mins(5);
/// A search without a result reads an older list again: the exercise may have
/// just been made in the app.
const TEMPLATE_MISS_AGE: Duration = Duration::from_secs(20);
const TEMPLATE_CACHE_KEYS: usize = 16;
const TEMPLATE_CACHE_BYTES: usize = 2 * 1024 * 1024;
const MAX_ERROR_BYTES: usize = 4096;
const JSON: &str = "application/json";

#[derive(Default)]
struct TemplateCache {
    generation: u64,
    entries: HashMap<[u8; 32], (Instant, Arc<Vec<Value>>)>,
}

#[derive(Debug, Error)]
pub enum HevyError {
    #[error("hevy_api_key_missing")]
    ApiKeyMissing,
    #[error("invalid Hevy request: {0}")]
    InvalidInput(String),
    #[error("hevy_api_key_rejected")]
    Unauthorized,
    #[error("Hevy resource not found")]
    NotFound,
    #[error("Hevy resource conflict")]
    Conflict,
    #[error("Hevy API rate limit exceeded")]
    RateLimited,
    #[error("Hevy API returned HTTP {status}")]
    Upstream {
        status: u16,
        message: Option<String>,
    },
    #[error("{}", crate::upstream::transport(.0))]
    Transport(#[source] reqwest::Error),
    #[error("Hevy API returned invalid JSON")]
    InvalidJson(#[source] serde_json::Error),
    #[error("Hevy answered with a web page instead of data; it may be in maintenance")]
    WebPage,
    #[error("Hevy API returned an invalid response: {0}")]
    InvalidResponse(&'static str),
    #[error("could not serialize Hevy request")]
    Serialization(#[source] serde_json::Error),
    /// A read that a change needs first failed, so nothing was changed.
    #[error("{0}")]
    BeforeChange(Box<Self>),
}

impl HevyError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::ApiKeyMissing => "hevy_api_key_missing",
            Self::InvalidInput(_) => "hevy_invalid_input",
            Self::Unauthorized => "hevy_api_key_rejected",
            Self::NotFound => "hevy_not_found",
            Self::Conflict => "hevy_conflict",
            Self::RateLimited => "hevy_rate_limited",
            Self::Upstream { .. } => "hevy_upstream_error",
            Self::Transport(_) => "hevy_transport_error",
            Self::InvalidJson(_) | Self::InvalidResponse(_) | Self::WebPage => {
                "hevy_invalid_response"
            }
            Self::Serialization(_) => "hevy_serialization_error",
            Self::BeforeChange(error) => error.code(),
        }
    }

    /// Whether Hevy may have carried out the request despite this error.
    pub fn outcome_unknown(&self) -> bool {
        match self {
            Self::Transport(error) => !error.is_connect(),
            Self::InvalidJson(_) | Self::WebPage => true,
            Self::Upstream { status, .. } => *status >= 500,
            _ => false,
        }
    }
}

#[derive(Clone)]
pub struct HevyClient {
    http: reqwest::Client,
    base_url: Url,
    api_key: Option<String>,
    templates: Arc<Mutex<TemplateCache>>,
}

impl std::fmt::Debug for HevyClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HevyClient")
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish_non_exhaustive()
    }
}

impl HevyClient {
    pub fn new(base_url: &str) -> anyhow::Result<Self> {
        let mut base_url = Url::parse(base_url)?;
        anyhow::ensure!(
            matches!(base_url.scheme(), "http" | "https") && base_url.host_str().is_some(),
            "Hevy base URL must be an absolute http(s) URL"
        );
        anyhow::ensure!(
            base_url.username().is_empty() && base_url.password().is_none(),
            "Hevy base URL must not contain a user name or password"
        );
        if !base_url.path().ends_with('/') {
            let path = format!("{}/", base_url.path());
            base_url.set_path(&path);
        }
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            // reqwest would resend `api-key` to another host and turn a
            // redirected write into a GET.
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("hevy-mcp/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            http,
            base_url,
            api_key: None,
            templates: Arc::default(),
        })
    }

    /// Clone the shared HTTP client and base URL with one request's Hevy key.
    #[must_use]
    pub fn with_api_key(&self, key: &str) -> Self {
        Self {
            http: self.http.clone(),
            base_url: self.base_url.clone(),
            api_key: (!key.trim().is_empty()).then(|| key.to_owned()),
            templates: Arc::clone(&self.templates),
        }
    }

    pub async fn user_info(&self) -> Result<Value, HevyError> {
        self.get_json("v1/user/info", Vec::new()).await
    }

    pub async fn list_workouts(
        &self,
        page: Option<u32>,
        page_size: Option<u32>,
    ) -> Result<Value, HevyError> {
        let (query, note) = pagination_query(page, page_size, MAX_STANDARD_PAGE_SIZE);
        self.get_page("v1/workouts", query)
            .await
            .map(|value| with_pagination_note(value, note))
    }

    /// The workouts that started from `from` up to `to`, newest first as Hevy lists them.
    pub async fn workouts_between(
        &self,
        from: Option<&str>,
        to: Option<&str>,
    ) -> Result<Value, HevyError> {
        const PAGES: u64 = 40;
        const MOST: usize = 50;
        let from = moment(from, "from")?;
        let to = moment(to, "to")?;
        if from.zip(to).is_some_and(|(from, to)| to <= from) {
            return Err(HevyError::InvalidInput("to must be after from".to_owned()));
        }
        let (mut workouts, mut pages) = self.workout_page(1).await?;
        let mut first = 1;
        if let Some(to) = to.filter(|to| all_later(&workouts, *to)) {
            // Newest first: halve the way to the first page that goes back before `to`.
            let (mut later, mut page) = (1, pages);
            while page > later + 1 {
                let middle = u64::midpoint(later, page);
                if all_later(&self.workout_page(middle).await?.0, to) {
                    later = middle;
                } else {
                    page = middle;
                }
            }
            if page > 1 {
                first = page;
                (workouts, pages) = self.workout_page(page).await?;
            }
        }
        let mut found = Vec::new();
        for page in first..first + PAGES {
            if page > first {
                (workouts, pages) = self.workout_page(page).await?;
            }
            let mut older = !workouts.is_empty();
            for workout in std::mem::take(&mut workouts) {
                let start = started(&workout);
                older &= start.is_some_and(|start| from.is_some_and(|from| start < from));
                // One without a readable time is shown rather than dropped.
                if start.is_none_or(|start| {
                    from.is_none_or(|from| start >= from) && to.is_none_or(|to| start < to)
                }) {
                    found.push(workout);
                }
            }
            if found.len() > MOST {
                found.truncate(MOST);
                let note = format!(
                    "Only the newest {MOST}; set `to` to the start of the last one for more."
                );
                return Ok(json!({ "workouts": found, PAGINATION_NOTE_KEY: note }));
            }
            if older || page >= pages {
                return Ok(json!({ "count": found.len(), "workouts": found }));
            }
        }
        let note = "Not all workouts were read; use a shorter time span.";
        Ok(json!({ "workouts": found, PAGINATION_NOTE_KEY: note }))
    }

    /// One page of workouts and the number of pages.
    async fn workout_page(&self, page: u64) -> Result<(Vec<Value>, u64), HevyError> {
        let query = vec![
            ("page".to_owned(), page.to_string()),
            ("pageSize".to_owned(), MAX_STANDARD_PAGE_SIZE.to_string()),
        ];
        let mut answer = self.get_page("v1/workouts", query).await?;
        let pages = answer["page_count"].as_u64().unwrap_or(0);
        match answer["workouts"].take() {
            Value::Array(workouts) => Ok((workouts, pages)),
            _ => Err(HevyError::InvalidResponse("list without workouts")),
        }
    }

    pub async fn get_workout(&self, workout_id: &str) -> Result<Value, HevyError> {
        validate_id(workout_id, "workout_id")?;
        self.get_json(&format!("v1/workouts/{workout_id}"), Vec::new())
            .await
    }

    pub async fn create_workout(&self, workout: &WorkoutInput) -> Result<Value, HevyError> {
        workout.validate()?;
        self.post_json("v1/workouts", &json!({ "workout": workout }))
            .await
            .map(|answer| with_privacy(single(answer, "workout"), workout.is_private))
    }

    pub async fn update_workout(
        &self,
        workout_id: &str,
        workout: &WorkoutInput,
    ) -> Result<Value, HevyError> {
        validate_id(workout_id, "workout_id")?;
        workout.validate()?;
        self.put_json(
            &format!("v1/workouts/{workout_id}"),
            &json!({ "workout": workout }),
        )
        .await
        .map(|answer| with_privacy(single(answer, "workout"), workout.is_private))
    }

    /// Changes only the title or the description. Hevy replaces a workout as a whole, so the rest
    /// is read first and sent back.
    pub async fn rename_workout(
        &self,
        workout_id: &str,
        title: Option<&str>,
        description: Option<&str>,
        is_private: bool,
    ) -> Result<Value, HevyError> {
        if title.is_none() && description.is_none() {
            return Err(HevyError::InvalidInput(
                "give a title or a description".to_owned(),
            ));
        }
        let mut workout = self.stored_workout(workout_id).await?;
        if let Some(title) = title {
            title.clone_into(&mut workout.title);
        }
        if let Some(description) = description {
            workout.description = Some(description.to_owned());
        }
        workout.is_private = is_private;
        self.update_workout(workout_id, &workout).await
    }

    /// Changes the named fields of one set and sends the rest back as it was.
    pub async fn update_set(
        &self,
        workout_id: &str,
        (exercise, set): (usize, usize),
        changes: &SetChanges,
        is_private: bool,
    ) -> Result<Value, HevyError> {
        if changes.is_empty() {
            return Err(HevyError::InvalidInput(
                "name at least one field to change".to_owned(),
            ));
        }
        let mut workout = self.stored_workout(workout_id).await?;
        let sets = workout
            .exercises
            .get_mut(exercise)
            .and_then(|exercise| exercise.sets.get_mut(set));
        let Some(stored) = sets else {
            return Err(HevyError::InvalidInput(format!(
                "there is no set {set} in exercise {exercise}; take both `index` values from get_workout, they start at 0"
            )));
        };
        changes.apply(stored);
        workout.is_private = is_private;
        self.update_workout(workout_id, &workout).await
    }

    async fn stored_workout(&self, workout_id: &str) -> Result<WorkoutInput, HevyError> {
        self.get_workout(workout_id)
            .await
            .map_err(|error| HevyError::BeforeChange(Box::new(error)))
            .and_then(|stored| as_input(&stored))
    }

    pub async fn count_workouts(&self) -> Result<Value, HevyError> {
        self.get_json("v1/workouts/count", Vec::new()).await
    }

    pub async fn list_workout_events(
        &self,
        since: Option<&str>,
        page: Option<u32>,
        page_size: Option<u32>,
    ) -> Result<Value, HevyError> {
        let (mut query, note) = pagination_query(page, page_size, MAX_STANDARD_PAGE_SIZE);
        if let Some(since) = nonempty_optional(since, "since")? {
            validate_day_of(since, "since")?;
            query.push(("since".to_owned(), since.to_owned()));
        }
        self.get_page("v1/workouts/events", query)
            .await
            .map(|value| with_pagination_note(value, note))
    }

    pub async fn list_routines(
        &self,
        page: Option<u32>,
        page_size: Option<u32>,
    ) -> Result<Value, HevyError> {
        let (query, note) = pagination_query(page, page_size, MAX_STANDARD_PAGE_SIZE);
        self.get_page("v1/routines", query)
            .await
            .map(|value| with_pagination_note(value, note))
    }

    pub async fn get_routine(&self, routine_id: &str) -> Result<Value, HevyError> {
        validate_id(routine_id, "routine_id")?;
        self.get_json(&format!("v1/routines/{routine_id}"), Vec::new())
            .await
    }

    pub async fn create_routine(&self, routine: &RoutineInput) -> Result<Value, HevyError> {
        routine.validate()?;
        self.post_json("v1/routines", &json!({ "routine": routine }))
            .await
            .map(|answer| single(answer, "routine"))
    }

    pub async fn update_routine(
        &self,
        routine_id: &str,
        routine: &RoutineInput,
    ) -> Result<Value, HevyError> {
        validate_id(routine_id, "routine_id")?;
        routine.validate()?;
        self.put_json(
            &format!("v1/routines/{routine_id}"),
            &json!({ "routine": routine }),
        )
        .await
        .map(|answer| single(answer, "routine"))
    }

    pub async fn list_exercise_templates(
        &self,
        page: Option<u32>,
        page_size: Option<u32>,
    ) -> Result<Value, HevyError> {
        let (query, note) = pagination_query(page, page_size, MAX_TEMPLATE_PAGE_SIZE);
        self.get_page("v1/exercise_templates", query)
            .await
            .map(|value| with_pagination_note(value, note))
    }

    pub async fn search_exercise_templates(
        &self,
        search: &str,
        page: Option<u32>,
        page_size: Option<u32>,
    ) -> Result<Value, HevyError> {
        let search = search.to_lowercase();
        let words: Vec<&str> = search
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .collect();
        if words.is_empty() || search.len() > 256 {
            return Err(HevyError::InvalidInput(
                "query must contain a letter or digit and at most 256 bytes".to_owned(),
            ));
        }
        let Paging {
            page,
            page_size,
            note,
        } = pagination(page, page_size, MAX_TEMPLATE_PAGE_SIZE);
        let found = |template: &&Value| words.iter().all(|word| template_matches(template, word));
        let mut templates = self.search_templates(TEMPLATE_CACHE_TTL).await?;
        if !templates.iter().any(|template| found(&template)) {
            templates = self.search_templates(TEMPLATE_MISS_AGE).await?;
        }
        // The words as typed come first: `lats` is a muscle, `lat` also begins
        // Lateral Raise.
        let (mut matches, similar): (Vec<Value>, Vec<Value>) = templates
            .iter()
            .filter(found)
            .cloned()
            .partition(|template| words.iter().all(|word| template_contains(template, word)));
        matches.extend(similar);

        let total = matches.len();
        let page_size_usize = usize::try_from(page_size).unwrap_or(usize::MAX);
        let start = usize::try_from(page.saturating_sub(1))
            .unwrap_or(usize::MAX)
            .saturating_mul(page_size_usize);
        let page_matches: Vec<Value> = matches
            .into_iter()
            .skip(start)
            .take(page_size_usize)
            .collect();
        let page_count = total.div_ceil(page_size_usize);
        let mut answer = json!({
            "page": page,
            "page_count": page_count,
            "total_count": total,
            "exercise_templates": page_matches,
        });
        if total == 0 {
            answer["hint"] = json!(
                "Hevy's own titles are English, such as Squat (Barbell). Try fewer words or a muscle group such as quadriceps before creating an exercise."
            );
        }
        Ok(with_pagination_note(answer, note))
    }

    fn template_cache_key(&self) -> Result<[u8; 32], HevyError> {
        let key = self.api_key.as_deref().ok_or(HevyError::ApiKeyMissing)?;
        Ok(Sha256::digest(key.as_bytes()).into())
    }

    /// Cache complete successful lists only, isolated by the full key digest.
    /// No lock is held over an upstream request and errors are never cached.
    async fn search_templates(&self, max_age: Duration) -> Result<Arc<Vec<Value>>, HevyError> {
        let key = self.template_cache_key()?;
        let generation = {
            let mut cache = self
                .templates
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache
                .entries
                .retain(|_, (created, _)| created.elapsed() < TEMPLATE_CACHE_TTL);
            if let Some((created, templates)) = cache.entries.get(&key)
                && created.elapsed() < max_age
            {
                return Ok(Arc::clone(templates));
            }
            cache.generation
        };
        let mut templates = Vec::new();
        let mut bytes = 0;
        for api_page in 1..=MAX_TEMPLATE_SEARCH_PAGES {
            let response = self
                .list_exercise_templates(Some(api_page), Some(MAX_TEMPLATE_PAGE_SIZE))
                .await?;
            bytes += response.to_string().len();
            let page = response
                .get("exercise_templates")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    HevyError::InvalidResponse("Hevy response omitted exercise_templates")
                })?;
            templates.extend(page.iter().cloned());
            let page_count = response
                .get("page_count")
                .and_then(Value::as_u64)
                .and_then(|value| u32::try_from(value).ok())
                .unwrap_or(api_page);
            if page.is_empty() && api_page < page_count {
                return Err(HevyError::InvalidResponse(
                    "empty non-final exercise template page",
                ));
            }
            if api_page >= page_count {
                let templates = Arc::new(templates);
                let mut cache = self
                    .templates
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if bytes <= TEMPLATE_CACHE_BYTES && cache.generation == generation {
                    if cache.entries.len() >= TEMPLATE_CACHE_KEYS {
                        // Bounded memory even when callers rotate arbitrary bearer values.
                        cache.entries.clear();
                    }
                    cache
                        .entries
                        .insert(key, (Instant::now(), Arc::clone(&templates)));
                }
                drop(cache);
                return Ok(templates);
            }
        }
        Err(HevyError::InvalidInput(
            "exercise template result exceeded safety page limit".to_owned(),
        ))
    }

    pub async fn get_exercise_template(
        &self,
        exercise_template_id: &str,
    ) -> Result<Value, HevyError> {
        validate_id(exercise_template_id, "exercise_template_id")?;
        self.get_json(
            &format!("v1/exercise_templates/{exercise_template_id}"),
            Vec::new(),
        )
        .await
    }

    fn forget_templates(&self, key: &[u8; 32]) {
        let mut cache = self
            .templates
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.generation = cache.generation.wrapping_add(1);
        cache.entries.remove(key);
    }

    pub async fn create_exercise_template(
        &self,
        body: &CreateExerciseTemplateBody,
    ) -> Result<Value, HevyError> {
        body.validate()?;
        let key = self.template_cache_key()?;
        let result = self.post_json("v1/exercise_templates", body).await;
        // Also after an error: Hevy may have stored the template.
        self.forget_templates(&key);
        // Hevy answers with the id alone. The template is made, so a failed
        // read is no error.
        let created = result?;
        if let Some(id) = created["id"].as_str()
            && let Ok(saved) = self.get_exercise_template(id).await
        {
            return Ok(saved);
        }
        Ok(created)
    }

    pub async fn list_routine_folders(
        &self,
        page: Option<u32>,
        page_size: Option<u32>,
    ) -> Result<Value, HevyError> {
        let (query, note) = pagination_query(page, page_size, MAX_STANDARD_PAGE_SIZE);
        self.get_page("v1/routine_folders", query)
            .await
            .map(|value| with_pagination_note(value, note))
    }

    pub async fn get_routine_folder(&self, folder_id: u64) -> Result<Value, HevyError> {
        self.get_json(&format!("v1/routine_folders/{folder_id}"), Vec::new())
            .await
    }

    pub async fn create_routine_folder(
        &self,
        body: &CreateRoutineFolderBody,
    ) -> Result<Value, HevyError> {
        if body.routine_folder.title.trim().is_empty() {
            return Err(HevyError::InvalidInput(
                "routine folder title must not be empty".to_owned(),
            ));
        }
        self.post_json("v1/routine_folders", body).await
    }

    /// Hevy's own default here is its maximum, 100 a page.
    pub async fn list_pinned_notes(
        &self,
        exercise_template_id: Option<&str>,
        page: Option<u32>,
        page_size: Option<u32>,
    ) -> Result<Value, HevyError> {
        let page_size = page_size.or(Some(MAX_TEMPLATE_PAGE_SIZE));
        let (mut query, note) = pagination_query(page, page_size, MAX_TEMPLATE_PAGE_SIZE);
        if let Some(id) = exercise_template_id {
            validate_id(id, "exercise_template_id")?;
            query.push(("exercise_template_id".to_owned(), id.to_owned()));
        }
        // With an exercise, it can also be that one that Hevy does not know.
        let answer = if exercise_template_id.is_some() {
            self.get_json("v1/pinned_notes", query).await
        } else {
            self.get_page("v1/pinned_notes", query).await
        };
        answer.map(|value| with_pagination_note(value, note))
    }

    pub async fn create_pinned_note(
        &self,
        exercise_template_id: &str,
        content: &str,
    ) -> Result<Value, HevyError> {
        validate_id(exercise_template_id, "exercise_template_id")?;
        validate_note(content)?;
        let note = json!({ "exercise_template_id": exercise_template_id, "content": content });
        self.post_json("v1/pinned_notes", &json!({ "pinned_note": note }))
            .await
    }

    pub async fn update_pinned_note(
        &self,
        note_id: &str,
        content: &str,
    ) -> Result<Value, HevyError> {
        validate_id(note_id, "note_id")?;
        validate_note(content)?;
        let body = json!({ "pinned_note": { "content": content } });
        self.put_json(&format!("v1/pinned_notes/{note_id}"), &body)
            .await
    }

    pub async fn delete_pinned_note(&self, note_id: &str) -> Result<Value, HevyError> {
        validate_id(note_id, "note_id")?;
        let path = format!("v1/pinned_notes/{note_id}");
        self.request_json(Method::DELETE, &path, Vec::new(), None)
            .await
    }

    pub async fn get_exercise_history(
        &self,
        exercise_template_id: &str,
        start_date: Option<&str>,
        end_date: Option<&str>,
    ) -> Result<Value, HevyError> {
        validate_id(exercise_template_id, "exercise_template_id")?;
        let mut query = Vec::new();
        if let Some(start_date) = nonempty_optional(start_date, "start_date")? {
            validate_day_of(start_date, "start_date")?;
            query.push(("start_date".to_owned(), start_date.to_owned()));
        }
        if let Some(end_date) = nonempty_optional(end_date, "end_date")? {
            validate_day_of(end_date, "end_date")?;
            query.push(("end_date".to_owned(), end_date.to_owned()));
        }
        self.get_json(
            &format!("v1/exercise_history/{exercise_template_id}"),
            query,
        )
        .await
        .map(by_workout)
    }

    pub async fn list_body_measurements(
        &self,
        page: Option<u32>,
        page_size: Option<u32>,
    ) -> Result<Value, HevyError> {
        let (query, note) = pagination_query(page, page_size, MAX_STANDARD_PAGE_SIZE);
        self.get_page("v1/body_measurements", query)
            .await
            .map(|value| with_pagination_note(value, note))
    }

    pub async fn get_body_measurement(&self, date: &str) -> Result<Value, HevyError> {
        validate_date(date)?;
        self.get_json(&format!("v1/body_measurements/{date}"), Vec::new())
            .await
            .map(without_nulls)
            .map_err(|error| match error {
                HevyError::NotFound => HevyError::InvalidInput(format!(
                    "there is no body measurement for {date}; list_body_measurements shows the dates that have one"
                )),
                other => other,
            })
    }

    pub async fn create_body_measurement(
        &self,
        body: &BodyMeasurementInput,
    ) -> Result<Value, HevyError> {
        validate_date(&body.date)?;
        let answer = self.post_json("v1/body_measurements", body).await?;
        let sent = serde_json::to_value(body).map_err(HevyError::Serialization)?;
        Ok(answer_or(answer, sent))
    }

    pub async fn update_body_measurement(
        &self,
        date: &str,
        changes: &MeasurementChanges,
    ) -> Result<Value, HevyError> {
        validate_date(date)?;
        let path = format!("v1/body_measurements/{date}");
        let stored = self
            .get_json(&path, Vec::new())
            .await
            .map_err(|error| HevyError::BeforeChange(Box::new(no_measurement(error, date))))?;
        if stored["date"].as_str().is_none() {
            return Err(HevyError::InvalidResponse(
                "body measurement without a date",
            ));
        }
        // Hevy empties what is left out.
        let mut body = serde_json::to_value(UpdateBodyMeasurementInput::default())
            .map_err(HevyError::Serialization)?;
        for (name, value) in body.as_object_mut().into_iter().flatten() {
            *value = changes.0.get(name).unwrap_or_else(|| &stored[name]).clone();
        }
        let answer = self
            .put_json(&path, &body)
            .await
            .map_err(|error| no_measurement(error, date))?;
        body["date"] = Value::from(date);
        Ok(answer_or(answer, body))
    }

    pub async fn add_workout_picture(
        &self,
        workout_id: &str,
        picture: &str,
    ) -> Result<Value, HevyError> {
        validate_id(workout_id, "workout_id")?;
        let path = format!("v1/workouts/{workout_id}/images");
        let picture = decode_picture(picture)?;
        self.request_json(Method::POST, &path, Vec::new(), Some(picture))
            .await
    }

    pub async fn set_body_picture(&self, date: &str, picture: &str) -> Result<Value, HevyError> {
        validate_date(date)?;
        let path = format!("v1/body_measurements/{date}/image");
        let picture = decode_picture(picture)?;
        self.request_json(Method::PUT, &path, Vec::new(), Some(picture))
            .await
            .map_err(|error| no_measurement(error, date))
    }

    async fn get_json(&self, path: &str, query: Vec<(String, String)>) -> Result<Value, HevyError> {
        self.request_json(Method::GET, path, query, None).await
    }

    /// [`Self::get_json`] for a page of a list: Hevy answers 404 after the last one.
    async fn get_page(&self, path: &str, query: Vec<(String, String)>) -> Result<Value, HevyError> {
        self.get_json(path, query).await.map_err(|error| match error {
            HevyError::NotFound => HevyError::InvalidInput(
                "there is no such page: the list ends before it, or is empty. `page_count` of page 1 says how many there are"
                    .to_owned(),
            ),
            other => other,
        })
    }

    async fn post_json<T: Serialize + Sync>(
        &self,
        path: &str,
        body: &T,
    ) -> Result<Value, HevyError> {
        let body = serde_json::to_vec(body).map_err(HevyError::Serialization)?;
        self.request_json(Method::POST, path, Vec::new(), Some((JSON, body)))
            .await
    }

    async fn put_json<T: Serialize + Sync>(
        &self,
        path: &str,
        body: &T,
    ) -> Result<Value, HevyError> {
        let body = serde_json::to_vec(body).map_err(HevyError::Serialization)?;
        self.request_json(Method::PUT, path, Vec::new(), Some((JSON, body)))
            .await
    }

    async fn request_json(
        &self,
        method: Method,
        path: &str,
        query: Vec<(String, String)>,
        body: Option<(&'static str, Vec<u8>)>,
    ) -> Result<Value, HevyError> {
        let api_key = self.api_key.as_deref().ok_or(HevyError::ApiKeyMissing)?;
        let url = self
            .base_url
            .join(path)
            .map_err(|error| HevyError::InvalidInput(error.to_string()))?;
        let is_read = method == Method::GET;
        let mut request = self
            .http
            .request(method, url)
            .header("api-key", api_key)
            .query(&query);
        if let Some((content_type, body)) = body {
            request = request.header(CONTENT_TYPE, content_type).body(body);
        }
        let mut response = request.send().await.map_err(HevyError::Transport)?;
        let status = response.status();
        if !status.is_success() {
            let mut error = map_status(status);
            if let HevyError::Upstream { message, .. } = &mut error {
                // Read a bounded JSON diagnostic, never a raw HTML/proxy body.
                let mut bytes = Vec::new();
                while let Ok(Some(chunk)) = response.chunk().await {
                    if bytes.len() + chunk.len() > MAX_ERROR_BYTES {
                        bytes.clear();
                        break;
                    }
                    bytes.extend_from_slice(&chunk);
                }
                *message = upstream_message(&bytes, api_key);
            }
            return Err(error);
        }
        let web_page = crate::upstream::is_web_page(response.headers());
        let bytes = response.bytes().await.map_err(HevyError::Transport)?;
        if bytes.is_empty() && !is_read {
            return Ok(json!({ "ok": true }));
        }
        if web_page {
            return Err(HevyError::WebPage);
        }
        if is_read {
            // Every read answers with an object; anything else is no data.
            return serde_json::from_slice::<serde_json::Map<_, _>>(&bytes)
                .map(Value::Object)
                .map_err(HevyError::InvalidJson);
        }
        serde_json::from_slice(&bytes).map_err(HevyError::InvalidJson)
    }
}

/// The bytes of a base64 picture and its type, read from the bytes.
fn decode_picture(base64: &str) -> Result<(&'static str, Vec<u8>), HevyError> {
    // Line breaks are allowed: many tools wrap base64.
    let text: String = base64.split_ascii_whitespace().collect();
    let bytes = STANDARD.decode(text).map_err(|_| {
        HevyError::InvalidInput(
            "image_base64 is not base64; send the file's bytes only, without `data:`".to_owned(),
        )
    })?;
    let content_type = match bytes.as_slice() {
        [0xff, 0xd8, 0xff, ..] => "image/jpeg",
        [0x89, b'P', b'N', b'G', ..] => "image/png",
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => "image/webp",
        _ => {
            return Err(HevyError::InvalidInput(
                "image_base64 must be a JPEG, PNG or WebP picture".to_owned(),
            ));
        }
    };
    Ok((content_type, bytes))
}

fn without_nulls(mut value: Value) -> Value {
    if let Some(fields) = value.as_object_mut() {
        fields.retain(|_, value| !value.is_null());
    }
    value
}

/// Hevy puts the one workout or routine that it created into a list.
fn single(mut answer: Value, key: &str) -> Value {
    if let Some(entry) = answer.get_mut(key)
        && let Some([_]) = entry.as_array().map(Vec::as_slice)
    {
        *entry = entry[0].take();
    }
    answer
}

/// A workout as Hevy returns it, in the form in which Hevy takes it. Whatever does not fit that
/// form is an error, so that nothing is lost without a word.
fn as_input(stored: &Value) -> Result<WorkoutInput, HevyError> {
    let each = |list: &Value, change: &dyn Fn(&Value) -> Value| {
        list.as_array()
            .map_or(Value::Null, |list| list.iter().map(change).collect())
    };
    // 5.0 is 5; 7.5 stays and is refused below.
    let whole = |value: &Value| {
        let text = value.as_f64().map(|number| number.to_string());
        text.and_then(|text| text.parse::<u32>().ok())
            .map_or_else(|| value.clone(), Value::from)
    };
    let set = |set: &Value| {
        let meters = &set["distance_meters"];
        json!({
            "type": set["type"], "weight_kg": set["weight_kg"], "reps": whole(&set["reps"]),
            "distance_meters": meters.as_f64().map_or_else(|| meters.clone(), |m| whole(&json!(m.round()))),
            "duration_seconds": whole(&set["duration_seconds"]),
            "custom_metric": set["custom_metric"], "rpe": set["rpe"],
        })
    };
    let exercise = |exercise: &Value| {
        // Several notes, should Hevy ever return them: only the text is taken back.
        let pinned = match each(
            &exercise["pinned_notes"],
            &|note| json!({"content": note["content"]}),
        ) {
            Value::Array(none) if none.is_empty() => Value::Null,
            pinned => pinned,
        };
        let superset = match &exercise["supersets_id"] {
            Value::Null => &exercise["superset_id"],
            id => id,
        };
        json!({
            "exercise_template_id": exercise["exercise_template_id"], "superset_id": superset,
            "notes": exercise["notes"], "pinned_notes": pinned, "sets": each(&exercise["sets"], &set),
        })
    };
    serde_json::from_value(json!({
        "title": stored["title"], "description": stored["description"],
        "start_time": stored["start_time"], "end_time": stored["end_time"],
        "is_private": true, "exercises": each(&stored["exercises"], &exercise),
    }))
    .map_err(|_| HevyError::InvalidResponse("workout that cannot be sent back; use update_workout"))
}

/// Hevy never says whether a workout is private, so the answer repeats what was saved.
fn with_privacy(mut answer: Value, is_private: bool) -> Value {
    let workout = match answer.get("workout") {
        Some(_) => &mut answer["workout"],
        None => &mut answer,
    };
    if let Some(fields) = workout.as_object_mut() {
        fields.insert("is_private".to_owned(), json!(is_private));
    }
    answer
}

/// What was sent, when Hevy says no more than that it worked.
fn answer_or(answer: Value, sent: Value) -> Value {
    let sent = without_nulls(sent);
    match answer {
        Value::Object(fields)
            if fields
                .iter()
                .all(|(name, value)| name == "ok" && value == true) =>
        {
            sent
        }
        Value::Null => sent,
        answer => answer,
    }
}

/// A measurement has no id to look up, only a date that must exist first.
fn no_measurement(error: HevyError, date: &str) -> HevyError {
    match error {
        HevyError::NotFound => HevyError::InvalidInput(format!(
            "there is no body measurement for {date}; add it with create_body_measurement first"
        )),
        other => other,
    }
}

fn map_status(status: StatusCode) -> HevyError {
    match status {
        // Not 403: Hevy answers that when the account's plan limit is reached.
        StatusCode::UNAUTHORIZED => HevyError::Unauthorized,
        StatusCode::NOT_FOUND => HevyError::NotFound,
        StatusCode::CONFLICT => HevyError::Conflict,
        StatusCode::TOO_MANY_REQUESTS => HevyError::RateLimited,
        _ => HevyError::Upstream {
            status: status.as_u16(),
            message: None,
        },
    }
}

/// Expose only a short top-level diagnostic, with the request key redacted.
fn upstream_message(bytes: &[u8], api_key: &str) -> Option<String> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| value.get("error").and_then(Value::as_str))?;
    let normalized: String = message.chars().filter(|c| !c.is_control()).collect();
    let redacted = normalized.replace(api_key, "<redacted>");
    // Even a caller whose key is a substring of the redaction marker must
    // never receive that literal key through diagnostics.
    if redacted.contains(api_key) {
        return None;
    }
    let message: String = redacted.chars().take(512).collect();
    (!message.trim().is_empty()).then_some(message)
}

/// A page request after it has been brought inside Hevy's limits.
#[derive(Debug, PartialEq, Eq)]
struct Paging {
    page: u32,
    page_size: u32,
    /// Set when the request was adjusted, so the caller learns what it got.
    note: Option<String>,
}

/// Bring `page` and `page_size` inside Hevy's limits instead of refusing them.
///
/// An out-of-range value is a model asking for "more" or "the first page" in
/// the wrong units, and refusing it costs a turn and teaches nothing. The
/// input schema already states the bounds; this clamps whatever still arrives
/// and says so in the result.
fn pagination(page: Option<u32>, page_size: Option<u32>, max_page_size: u32) -> Paging {
    let mut notes = Vec::new();
    let requested_page = page.unwrap_or(DEFAULT_PAGE);
    let page = requested_page.max(1);
    if page != requested_page {
        notes.push("pages start at 1; page 0 was read as page 1".to_owned());
    }
    let requested_size = page_size.unwrap_or(DEFAULT_PAGE_SIZE);
    let page_size = requested_size.clamp(1, max_page_size);
    if requested_size > max_page_size {
        notes.push(format!(
            "page_size {requested_size} is above Hevy's maximum of {max_page_size}; \
             returned {max_page_size} per page, page_count says how many pages there are"
        ));
    } else if requested_size == 0 {
        notes.push("page_size 0 was read as 1".to_owned());
    }
    Paging {
        page,
        page_size,
        note: (!notes.is_empty()).then(|| notes.join("; ")),
    }
}

fn pagination_query(
    page: Option<u32>,
    page_size: Option<u32>,
    max_page_size: u32,
) -> (Vec<(String, String)>, Option<String>) {
    let paging = pagination(page, page_size, max_page_size);
    (
        vec![
            ("page".to_owned(), paging.page.to_string()),
            ("pageSize".to_owned(), paging.page_size.to_string()),
        ],
        paging.note,
    )
}

/// Attach the paging note, when there is one, to a list result object.
fn with_pagination_note(mut value: Value, note: Option<String>) -> Value {
    if let (Some(note), Some(object)) = (note, value.as_object_mut()) {
        object.insert(PAGINATION_NOTE_KEY.to_owned(), Value::String(note));
    }
    value
}

fn validate_id(value: &str, field: &str) -> Result<(), HevyError> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(HevyError::InvalidInput(format!(
            "{field} must be a Hevy id such as 79D0BB3A, not a name"
        )));
    }
    Ok(())
}

/// Hevy takes 1 to 10,000 characters.
fn validate_note(content: &str) -> Result<(), HevyError> {
    if content.trim().is_empty() || content.chars().count() > 10_000 {
        return Err(HevyError::InvalidInput(
            "content must have 1 to 10000 characters".to_owned(),
        ));
    }
    Ok(())
}

fn validate_date(date: &str) -> Result<(), HevyError> {
    let bytes = date.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| matches!(index, 4 | 7) || byte.is_ascii_digit())
    {
        return Err(HevyError::InvalidInput(
            "date must use YYYY-MM-DD".to_owned(),
        ));
    }
    let number = |part: &str| part.parse::<u32>().unwrap_or(0);
    let (year, month, day) = (number(&date[..4]), number(&date[5..7]), number(&date[8..]));
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        1..=12 => 31,
        _ => 0,
    };
    if !(1..=days).contains(&day) {
        return Err(HevyError::InvalidInput(format!(
            "there is no day {date} in the calendar"
        )));
    }
    Ok(())
}

/// Checks the day at the start of an ISO 8601 date or time.
fn validate_day_of(value: &str, field: &str) -> Result<(), HevyError> {
    if value
        .trim_start()
        .get(..10)
        .is_some_and(|day| validate_date(day).is_ok())
    {
        return Ok(());
    }
    Err(HevyError::InvalidInput(format!(
        "{field} must start with a day that exists, as YYYY-MM-DD"
    )))
}

fn started(workout: &Value) -> Option<jiff::Timestamp> {
    workout["start_time"].as_str().and_then(timestamp)
}

fn all_later(workouts: &[Value], to: jiff::Timestamp) -> bool {
    !workouts.is_empty()
        && workouts
            .iter()
            .all(|workout| started(workout).is_some_and(|start| start >= to))
}

fn timestamp(text: &str) -> Option<jiff::Timestamp> {
    text.trim().parse().ok()
}

fn moment(text: Option<&str>, field: &str) -> Result<Option<jiff::Timestamp>, HevyError> {
    text.map(|text| {
        timestamp(text).ok_or_else(|| {
            HevyError::InvalidInput(format!(
                "{field} needs a day, a time and the user's offset, such as 2026-12-01T00:00:00+08:00"
            ))
        })
    })
    .transpose()
}

fn nonempty_optional<'a>(
    value: Option<&'a str>,
    field: &str,
) -> Result<Option<&'a str>, HevyError> {
    match value {
        Some(value) if value.trim().is_empty() => Err(HevyError::InvalidInput(format!(
            "{field} must not be empty"
        ))),
        other => Ok(other),
    }
}

/// Workouts in one answer of an exercise history. Five years of training made
/// an answer of 1 MB.
const MAX_HISTORY_WORKOUTS: usize = 200;

/// The working set with the most weight, of two the one with more repetitions,
/// distance or time, then the earlier one.
fn heaviest_set(rows: &[Value]) -> Option<Value> {
    let number = |row: &Value, key: &str| row[key].as_f64().unwrap_or(0.0);
    let start = |row: &Value| row["workout_start_time"].as_str().and_then(timestamp);
    let row = rows
        .iter()
        .filter(|row| number(row, "weight_kg") > 0.0 && row["set_type"] != "warmup")
        .max_by(|a, b| {
            number(a, "weight_kg")
                .total_cmp(&number(b, "weight_kg"))
                .then(number(a, "reps").total_cmp(&number(b, "reps")))
                .then(number(a, "distance_meters").total_cmp(&number(b, "distance_meters")))
                .then(number(a, "duration_seconds").total_cmp(&number(b, "duration_seconds")))
                .then(start(b).cmp(&start(a)))
        })?;
    let mut best = json!({
        "weight_kg": row["weight_kg"],
        "reps": row["reps"],
        "workout_id": row["workout_id"],
        "workout_start_time": row["workout_start_time"],
    });
    // A farmer's walk, a plank with a plate.
    for key in ["distance_meters", "duration_seconds"] {
        if !row[key].is_null() {
            best[key] = row[key].clone();
        }
    }
    Some(best)
}

/// For an exercise without weight: the farthest, longest or most repeated
/// working set, whichever its sets have, and of equals the earliest.
fn best_unweighted_set(rows: &[Value]) -> Option<(&'static str, Value)> {
    let start = |row: &Value| row["workout_start_time"].as_str().and_then(timestamp);
    [
        ("farthest_set", "distance_meters"),
        ("longest_set", "duration_seconds"),
        ("most_reps_set", "reps"),
    ]
    .into_iter()
    .find_map(|(name, field)| {
        let number = |row: &Value| row[field].as_f64().unwrap_or(0.0);
        let row = rows
            .iter()
            .filter(|row| number(row) > 0.0 && row["set_type"] != "warmup")
            .max_by(|a, b| {
                number(a)
                    .total_cmp(&number(b))
                    .then(start(b).cmp(&start(a)))
            })?;
        let mut best = json!({
            "workout_id": row["workout_id"],
            "workout_start_time": row["workout_start_time"],
        });
        for key in ["distance_meters", "duration_seconds", "reps"] {
            if !row[key].is_null() {
                best[key] = row[key].clone();
            }
        }
        Some((name, best))
    })
}

/// Puts the sets of an exercise history under their workout. Hevy repeats the
/// workout on every set, which made up two thirds of a long answer.
fn by_workout(mut history: Value) -> Value {
    const WORKOUT: [&str; 3] = ["workout_id", "workout_title", "workout_start_time"];
    let Some(rows) = history
        .get_mut("exercise_history")
        .and_then(Value::as_array_mut)
    else {
        return history;
    };
    let mut workouts: Vec<Value> = Vec::new();
    let best = heaviest_set(rows)
        .map(|set| ("heaviest_set", set))
        .or_else(|| best_unweighted_set(rows));
    for mut row in std::mem::take(rows) {
        let Some(set) = row.as_object_mut() else {
            continue;
        };
        let mut workout = serde_json::Map::new();
        for key in WORKOUT {
            if let Some(value) = set.remove(key) {
                workout.insert(key.to_owned(), value);
            }
        }
        set.remove("workout_end_time");
        set.remove("exercise_template_id");
        // Every other tool calls it `type`.
        if let Some(kind) = set.remove("set_type") {
            set.insert("type".to_owned(), kind);
        }
        let known = workouts.iter_mut().rev().find(|known| {
            WORKOUT
                .iter()
                .all(|key| known.get(key) == workout.get(*key))
        });
        if let Some(sets) = known
            .and_then(|known| known.get_mut("sets"))
            .and_then(Value::as_array_mut)
        {
            sets.push(row);
        } else {
            workout.insert("sets".to_owned(), json!([row]));
            workouts.push(Value::Object(workout));
        }
    }
    let start = |workout: &Value| {
        let start = workout.get("workout_start_time").and_then(Value::as_str);
        start.and_then(|start| start.parse::<jiff::Timestamp>().ok())
    };
    let all = workouts.len();
    if all > MAX_HISTORY_WORKOUTS {
        let mut starts: Vec<_> = workouts.iter().map(start).collect();
        starts.sort_unstable();
        // Two with the same start stay together, so that none gets lost.
        let first = starts[all - MAX_HISTORY_WORKOUTS];
        workouts.retain(|workout| start(workout) >= first);
    }
    let left_out = all - workouts.len();
    // Hevy promises no order.
    workouts.sort_by_key(|workout| std::cmp::Reverse(start(workout)));
    *rows = workouts;
    if let Some((name, set)) = best {
        history[name] = set;
    }
    if left_out > 0 {
        history["older_workouts"] = json!(left_out);
        history["note"] = json!(
            "Only the latest workouts are here. For the older ones, set end_date to the start of \
             the earliest one here, which may then come again."
        );
    }
    history
}

/// People write `squats`, `pullup` and `abs`; Hevy has `Squat (Barbell)`,
/// `Pull Up` and `abdominals`.
fn template_matches(template: &Value, word: &str) -> bool {
    let similar: &[&str] = match word {
        "abs" | "core" => &["abdominals"],
        "arm" | "arms" => &["arm", "biceps", "triceps", "forearms"],
        "back" => &["lats", "traps"],
        "leg" | "legs" => &["leg", "quadriceps", "hamstrings", "calves", "glutes"],
        "ups" => &["up"],
        _ if word.len() > 3 => &[word.strip_suffix('s').unwrap_or(word)],
        _ => &[],
    };
    let mut words = std::iter::once(&word).chain(similar);
    words.any(|word| template_contains(template, word))
}

fn template_contains(template: &Value, word: &str) -> bool {
    [
        "title",
        "primary_muscle_group",
        "equipment",
        "equipment_category",
    ]
    .into_iter()
    .filter_map(|field| template.get(field).and_then(Value::as_str))
    .chain(
        template
            .get("secondary_muscle_groups")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str),
    )
    .any(|value| {
        let value = value.to_lowercase();
        let joined: String = value.chars().filter(|c| c.is_alphanumeric()).collect();
        value.contains(word) || joined.contains(word)
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum WorkoutSetType {
    Warmup,
    Normal,
    Failure,
    Dropset,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkoutSetInput {
    #[serde(rename = "type")]
    #[schemars(rename = "type")]
    pub set_type: WorkoutSetType,
    pub weight_kg: Option<f64>,
    pub reps: Option<u32>,
    /// Whole meters: round a fractional value from a record you read.
    pub distance_meters: Option<u32>,
    pub duration_seconds: Option<u32>,
    /// Steps or floors of a stair machine.
    pub custom_metric: Option<f64>,
    /// Null or one of 6, 7, 7.5, 8, 8.5, 9, 9.5, 10.
    pub rpe: Option<f64>,
}

#[derive(Debug, Clone, Copy, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SetField {
    WeightKg,
    Reps,
    DistanceMeters,
    DurationSeconds,
    CustomMetric,
    Rpe,
}

/// The fields of a set to change; the others stay.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
pub struct SetChanges {
    #[serde(rename = "type", default, deserialize_with = "given")]
    #[schemars(rename = "type", with = "WorkoutSetType")]
    pub set_type: Option<WorkoutSetType>,
    #[serde(default, deserialize_with = "given")]
    #[schemars(with = "f64")]
    pub weight_kg: Option<f64>,
    #[serde(default, deserialize_with = "given")]
    #[schemars(with = "u32")]
    pub reps: Option<u32>,
    /// Whole meters.
    #[serde(default, deserialize_with = "given")]
    #[schemars(with = "u32")]
    pub distance_meters: Option<u32>,
    #[serde(default, deserialize_with = "given")]
    #[schemars(with = "u32")]
    pub duration_seconds: Option<u32>,
    /// Steps or floors of a stair machine.
    #[serde(default, deserialize_with = "given")]
    #[schemars(with = "f64")]
    pub custom_metric: Option<f64>,
    /// One of 6, 7, 7.5, 8, 8.5, 9, 9.5, 10.
    #[serde(default, deserialize_with = "given")]
    #[schemars(with = "f64")]
    pub rpe: Option<f64>,
    /// Fields to empty.
    #[serde(default)]
    pub empty: Vec<SetField>,
}

/// Refuses `null`: left alone and emptied would look the same.
fn given<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(deserializer)?.map_or_else(
        || {
            Err(serde::de::Error::custom(
                "null does not empty a field here; leave it out, or name it in `empty`",
            ))
        },
        |value| Ok(Some(value)),
    )
}

impl SetChanges {
    const fn is_empty(&self) -> bool {
        self.set_type.is_none()
            && self.weight_kg.is_none()
            && self.reps.is_none()
            && self.distance_meters.is_none()
            && self.duration_seconds.is_none()
            && self.custom_metric.is_none()
            && self.rpe.is_none()
            && self.empty.is_empty()
    }

    fn apply(&self, set: &mut WorkoutSetInput) {
        if let Some(set_type) = &self.set_type {
            set.set_type = set_type.clone();
        }
        set.weight_kg = self.weight_kg.or(set.weight_kg);
        set.reps = self.reps.or(set.reps);
        set.distance_meters = self.distance_meters.or(set.distance_meters);
        set.duration_seconds = self.duration_seconds.or(set.duration_seconds);
        set.custom_metric = self.custom_metric.or(set.custom_metric);
        set.rpe = self.rpe.or(set.rpe);
        for field in &self.empty {
            match field {
                SetField::WeightKg => set.weight_kg = None,
                SetField::Reps => set.reps = None,
                SetField::DistanceMeters => set.distance_meters = None,
                SetField::DurationSeconds => set.duration_seconds = None,
                SetField::CustomMetric => set.custom_metric = None,
                SetField::Rpe => set.rpe = None,
            }
        }
    }
}

impl WorkoutSetInput {
    fn validate(&self) -> Result<(), HevyError> {
        const ALLOWED_RPE: &[f64] = &[6.0, 7.0, 7.5, 8.0, 8.5, 9.0, 9.5, 10.0];
        if let Some(rpe) = self.rpe
            && !ALLOWED_RPE.contains(&rpe)
        {
            return Err(HevyError::InvalidInput(
                "rpe must be null or one of 6, 7, 7.5, 8, 8.5, 9, 9.5, 10".to_owned(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExerciseNoteInput {
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkoutExerciseInput {
    /// Required ID returned by list/search/get exercise template tools.
    pub exercise_template_id: String,
    /// Exercises with the same value form a superset. A record you read may call it
    /// `supersets_id`; send that value here.
    pub superset_id: Option<u32>,
    /// One note. Use `pinned_notes` for several.
    pub notes: Option<String>,
    /// The notes of this exercise, in order. Hevy then ignores `notes`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned_notes: Option<Vec<ExerciseNoteInput>>,
    /// The `type` of the exercise template names the fields a set needs: `weight_reps` weight and
    /// reps, `reps_only` reps, `duration` the seconds, `distance_duration` distance and seconds.
    pub sets: Vec<WorkoutSetInput>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkoutInput {
    pub title: String,
    pub description: Option<String>,
    /// ISO 8601 with offset, e.g. 2026-10-24T18:00:00+08:00.
    pub start_time: String,
    /// ISO 8601 with offset, e.g. 2026-10-24T19:00:00+08:00.
    pub end_time: String,
    /// True hides it from followers. For a new workout: if the user did not say, send true and
    /// tell them. For an update: Hevy does not show the present setting and every update sets it,
    /// so ask the user first, unless you know it from this conversation. If you cannot ask, send
    /// true and tell them.
    pub is_private: bool,
    pub exercises: Vec<WorkoutExerciseInput>,
}

impl WorkoutInput {
    fn validate(&self) -> Result<(), HevyError> {
        if self.title.trim().is_empty() {
            return Err(HevyError::InvalidInput(
                "workout title must not be empty".to_owned(),
            ));
        }
        if self.start_time.trim().is_empty() || self.end_time.trim().is_empty() {
            return Err(HevyError::InvalidInput(
                "workout start_time and end_time must not be empty".to_owned(),
            ));
        }
        validate_day_of(&self.start_time, "start_time")?;
        validate_day_of(&self.end_time, "end_time")?;
        // Hevy would read a time without an offset as UTC.
        let has_offset = |time: &str| {
            time.trim()
                .split_once(['T', 't', ' '])
                .is_some_and(|(_, clock)| clock.ends_with(['Z', 'z']) || clock.contains(['+', '-']))
        };
        if !has_offset(&self.start_time) || !has_offset(&self.end_time) {
            return Err(HevyError::InvalidInput(
                "workout start_time and end_time need the user's offset, such as 2026-10-24T18:00:00+08:00".to_owned(),
            ));
        }
        let moment = |time: &str| time.trim().parse::<jiff::Timestamp>().ok();
        if let (Some(start), Some(end)) = (moment(&self.start_time), moment(&self.end_time))
            && end < start
        {
            return Err(HevyError::InvalidInput(
                "end_time is before start_time; check the day of both".to_owned(),
            ));
        }
        for exercise in &self.exercises {
            validate_id(&exercise.exercise_template_id, "exercise_template_id")?;
            for set in &exercise.sets {
                set.validate()?;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RepRangeInput {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RoutineSetInput {
    #[serde(rename = "type")]
    #[schemars(rename = "type")]
    pub set_type: WorkoutSetType,
    pub weight_kg: Option<f64>,
    pub reps: Option<u32>,
    /// Whole meters: round a fractional value from a record you read.
    pub distance_meters: Option<u32>,
    pub duration_seconds: Option<u32>,
    /// Steps or floors of a stair machine.
    pub custom_metric: Option<f64>,
    pub rep_range: Option<RepRangeInput>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RoutineExerciseInput {
    /// Required ID returned by list/search/get exercise template tools.
    pub exercise_template_id: String,
    /// Exercises with the same value form a superset. A record you read may call it
    /// `supersets_id`; send that value here.
    pub superset_id: Option<u32>,
    pub rest_seconds: Option<u32>,
    /// One note. Use `pinned_notes` for several.
    pub notes: Option<String>,
    /// The notes of this exercise, in order. Hevy then ignores `notes`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned_notes: Option<Vec<ExerciseNoteInput>>,
    /// The `type` of the exercise template names the fields a set can have: `weight_reps` weight
    /// and reps, `reps_only` reps, `duration` the seconds, `distance_duration` distance or seconds
    /// or both. A routine has no `rpe`: leave it out when you copy a workout.
    pub sets: Vec<RoutineSetInput>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RoutineInput {
    pub title: String,
    /// Folder id from `list_routine_folders`. Without it the routine is in no folder; an update
    /// has to repeat the `folder_id` from `get_routine`, or the routine leaves its folder.
    pub folder_id: Option<u64>,
    /// Only for an update: `get_routine` does not return this, so ask the user first; Hevy may
    /// erase the notes when they are left out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    pub exercises: Vec<RoutineExerciseInput>,
}

impl RoutineInput {
    fn validate(&self) -> Result<(), HevyError> {
        if self.title.trim().is_empty() {
            return Err(HevyError::InvalidInput(
                "routine title must not be empty".to_owned(),
            ));
        }
        for exercise in &self.exercises {
            validate_id(&exercise.exercise_template_id, "exercise_template_id")?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CustomExerciseType {
    WeightReps,
    RepsOnly,
    BodyweightReps,
    BodyweightAssistedReps,
    Duration,
    WeightDuration,
    DistanceDuration,
    ShortDistanceWeight,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MuscleGroup {
    Abdominals,
    Shoulders,
    Biceps,
    Triceps,
    Forearms,
    Quadriceps,
    Hamstrings,
    Calves,
    Glutes,
    Abductors,
    Adductors,
    Lats,
    UpperBack,
    Traps,
    LowerBack,
    Chest,
    Cardio,
    Neck,
    FullBody,
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EquipmentCategory {
    None,
    Barbell,
    Dumbbell,
    Kettlebell,
    Machine,
    Plate,
    ResistanceBand,
    Suspension,
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CustomExerciseInput {
    pub title: String,
    pub exercise_type: CustomExerciseType,
    pub equipment_category: EquipmentCategory,
    pub muscle_group: MuscleGroup,
    #[serde(default)]
    pub other_muscles: Vec<MuscleGroup>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateExerciseTemplateBody {
    pub exercise: CustomExerciseInput,
}

impl CreateExerciseTemplateBody {
    fn validate(&self) -> Result<(), HevyError> {
        if self.exercise.title.trim().is_empty() {
            return Err(HevyError::InvalidInput(
                "exercise title must not be empty".to_owned(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RoutineFolderInput {
    pub title: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateRoutineFolderBody {
    pub routine_folder: RoutineFolderInput,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BodyMeasurementInput {
    pub date: String,
    #[serde(flatten)]
    pub measurements: UpdateBodyMeasurementInput,
}

/// The derived code would refuse an unknown field without naming the valid
/// ones, because of `flatten`.
impl<'de> Deserialize<'de> for BodyMeasurementInput {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let mut fields = serde_json::Map::deserialize(deserializer)?;
        let date = fields
            .remove("date")
            .ok_or_else(|| D::Error::missing_field("date"))?;
        Ok(Self {
            date: serde_json::from_value(date).map_err(D::Error::custom)?,
            measurements: serde_json::from_value(Value::Object(fields))
                .map_err(D::Error::custom)?,
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
/// Lengths without a unit in their name are in centimetres.
pub struct UpdateBodyMeasurementInput {
    pub weight_kg: Option<f64>,
    pub lean_mass_kg: Option<f64>,
    pub fat_percent: Option<f64>,
    pub neck_cm: Option<f64>,
    pub shoulder_cm: Option<f64>,
    pub chest_cm: Option<f64>,
    pub left_bicep_cm: Option<f64>,
    pub right_bicep_cm: Option<f64>,
    pub left_forearm_cm: Option<f64>,
    pub right_forearm_cm: Option<f64>,
    pub abdomen: Option<f64>,
    pub waist: Option<f64>,
    pub hips: Option<f64>,
    pub left_thigh: Option<f64>,
    pub right_thigh: Option<f64>,
    pub left_calf: Option<f64>,
    pub right_calf: Option<f64>,
}

/// The fields given, `null` included, which empties one.
#[derive(Debug, Clone)]
pub struct MeasurementChanges(serde_json::Map<String, Value>);

impl<'de> Deserialize<'de> for MeasurementChanges {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let fields = serde_json::Map::deserialize(deserializer)?;
        serde_json::from_value::<UpdateBodyMeasurementInput>(Value::Object(fields.clone()))
            .map_err(serde::de::Error::custom)?;
        Ok(Self(fields))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn a_measurement_keeps_the_fields_that_do_not_change() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/body_measurements/2026-12-28"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"date": "2026-12-28", "weight_kg": 81.2, "waist": 84.0, "picture": "x"}),
            ))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        let client = HevyClient::new(&server.uri()).unwrap().with_api_key("k");
        let changes = json!({"fat_percent": 17, "waist": null});
        let changes = serde_json::from_value(changes).unwrap();
        let answer = client
            .update_body_measurement("2026-12-28", &changes)
            .await
            .unwrap();
        let stored = json!({"date": "2026-12-28", "fat_percent": 17, "weight_kg": 81.2});
        assert_eq!(answer, stored);
        let requests = server.received_requests().await.unwrap();
        let sent: Value = requests.last().unwrap().body_json().unwrap();
        assert_eq!(sent["weight_kg"], 81.2);
        assert_eq!(sent["fat_percent"], 17);
        assert_eq!(sent["waist"], Value::Null);
        assert!(sent.get("picture").is_none() && sent.get("date").is_none());
        assert!(serde_json::from_value::<MeasurementChanges>(json!({"weight": 1})).is_err());
    }

    #[tokio::test]
    async fn pictures_are_sent_as_files_with_their_type() {
        use wiremock::matchers::body_bytes;
        let server = MockServer::start().await;
        let jpeg = [0xff, 0xd8, 0xff, 0xe0, 1];
        let png = *b"\x89PNG\r\n";
        Mock::given(method("POST"))
            .and(path("/v1/workouts/w-1/images"))
            .and(header("content-type", "image/jpeg"))
            .and(body_bytes(jpeg))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": "w-1"})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/v1/body_measurements/2026-12-27/image"))
            .and(header("content-type", "image/png"))
            .and(body_bytes(png))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"date": "2026-12-27"})))
            .expect(1)
            .mount(&server)
            .await;
        let client = HevyClient::new(&server.uri()).unwrap().with_api_key("key");
        let picture = STANDARD.encode(jpeg);
        let added = client.add_workout_picture("w-1", &picture).await.unwrap();
        assert_eq!(added, json!({"id": "w-1"}));
        // Tools such as `base64` wrap their output.
        let mut wrapped = STANDARD.encode(png);
        wrapped.insert_str(4, "\r\n");
        client
            .set_body_picture("2026-12-27", &wrapped)
            .await
            .unwrap();

        // Refused here: nothing more reaches Hevy.
        for wrong in ["", "data:image/jpeg;base64,/9j/", "R0lGODlh"] {
            assert!(client.add_workout_picture("w-1", wrong).await.is_err());
        }
        assert!(client.add_workout_picture("../x", &picture).await.is_err());
        assert!(client.set_body_picture("today", &picture).await.is_err());
    }

    #[tokio::test]
    async fn pinned_notes_are_listed_written_and_deleted() {
        use wiremock::matchers::body_json;
        let server = MockServer::start().await;
        let note = json!({"id": "n-1", "exercise_template_id": "A1", "content": "Elbows in"});
        Mock::given(method("GET"))
            .and(path("/v1/pinned_notes"))
            .and(query_param("pageSize", "100"))
            .and(query_param("exercise_template_id", "A1"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"page": 1, "page_count": 1, "pinned_notes": [note]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/pinned_notes"))
            .and(body_json(
                json!({"pinned_note": {"exercise_template_id": "A1", "content": "Elbows in"}}),
            ))
            .respond_with(ResponseTemplate::new(201).set_body_json(&note))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/v1/pinned_notes/n-1"))
            .and(body_json(json!({"pinned_note": {"content": "Pause"}})))
            .respond_with(ResponseTemplate::new(200).set_body_json(&note))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/v1/pinned_notes/n-1"))
            .respond_with(ResponseTemplate::new(204).insert_header("content-type", "text/html"))
            .expect(1)
            .mount(&server)
            .await;
        let client = HevyClient::new(&server.uri()).unwrap().with_api_key("key");

        let listed = client.list_pinned_notes(Some("A1"), None, None).await;
        assert_eq!(listed.unwrap()["pinned_notes"][0], note);
        let created = client.create_pinned_note("A1", "Elbows in").await;
        assert_eq!(created.unwrap(), note);
        client.update_pinned_note("n-1", "Pause").await.unwrap();
        let deleted = client.delete_pinned_note("n-1").await.unwrap();
        assert_eq!(deleted, json!({"ok": true}));

        // Refused here: nothing more reaches Hevy.
        assert!(client.create_pinned_note("A1", " ").await.is_err());
        let long = "ü".repeat(10_001);
        assert!(client.update_pinned_note("n-1", &long).await.is_err());
        assert!(client.delete_pinned_note("../workouts").await.is_err());
    }

    #[tokio::test]
    async fn workout_and_routine_writes_send_official_wrappers_and_fields() {
        use wiremock::matchers::body_json;
        let server = MockServer::start().await;
        let workout = json!({
            "title": "Fixture", "description": null,
            "start_time": "2026-10-24T01:00:00Z", "end_time": "2026-10-24T02:00:00Z",
            "is_private": true,
            "exercises": [{"exercise_template_id": "fixture-template", "superset_id": null,
                "notes": "test", "sets": [{"type": "normal", "weight_kg": 20.0, "reps": 5,
                "distance_meters": null, "duration_seconds": null, "custom_metric": null, "rpe": 8.0}]}]
        });
        let routine = json!({
            "title": "Fixture", "folder_id": 7,
            "exercises": [{"exercise_template_id": "fixture-template", "superset_id": null,
                "rest_seconds": 90, "notes": null, "sets": [{"type": "normal", "weight_kg": 20.0,
                "reps": null, "distance_meters": null, "duration_seconds": null,
                "custom_metric": null, "rep_range": {"start": 5, "end": 8}}]}]
        });
        for (verb, route, body) in [
            ("POST", "/v1/workouts", json!({"workout": workout})),
            (
                "PUT",
                "/v1/workouts/fixture-workout",
                json!({"workout": workout}),
            ),
            ("POST", "/v1/routines", json!({"routine": routine})),
            (
                "PUT",
                "/v1/routines/fixture-routine",
                json!({"routine": routine}),
            ),
        ] {
            Mock::given(method(verb))
                .and(path(route))
                .and(header("api-key", "fixture-key"))
                .and(body_json(body))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
                .expect(1)
                .mount(&server)
                .await;
        }
        let client = HevyClient::new(&server.uri())
            .unwrap()
            .with_api_key("fixture-key");
        let workout = serde_json::from_value(workout).unwrap();
        let routine = serde_json::from_value(routine).unwrap();
        client.create_workout(&workout).await.unwrap();
        client
            .update_workout("fixture-workout", &workout)
            .await
            .unwrap();
        client.create_routine(&routine).await.unwrap();
        client
            .update_routine("fixture-routine", &routine)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn workouts_between_two_moments_stop_at_the_first_older_page() {
        let server = MockServer::start().await;
        let workout = |id: &str, start: &str| json!({"id": id, "start_time": start});
        for (page, workouts) in [
            (
                "1",
                vec![
                    workout("d", "2026-12-20T10:00:00+00:00"),
                    workout("c", "2026-12-12T15:59:59+00:00"),
                ],
            ),
            (
                "2",
                vec![
                    workout("b", "2026-11-30T16:00:00+00:00"),
                    workout("a", "2026-11-30T15:59:59+00:00"),
                ],
            ),
            ("3", vec![workout("z", "2026-10-01T10:00:00+00:00")]),
        ] {
            Mock::given(method("GET"))
                .and(path("/v1/workouts"))
                .and(query_param("page", page))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(
                        json!({"page": page, "page_count": 9, "workouts": workouts}),
                    ),
                )
                .expect(1)
                .mount(&server)
                .await;
        }
        let client = HevyClient::new(&server.uri())
            .unwrap()
            .with_api_key("fixture-key");
        let between = client
            .workouts_between(
                Some("2026-12-01T00:00:00+08:00"),
                Some("2026-12-13T00:00:00+08:00"),
            )
            .await
            .unwrap();
        let ids: Vec<_> = between["workouts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| &w["id"])
            .collect();
        assert_eq!(ids, ["c", "b"]);
        assert_eq!(between["count"], 2);
        for (from, to) in [
            ("2026-12-01", None),
            ("2026-12-02T00:00:00Z", Some("2026-12-01T00:00:00Z")),
        ] {
            assert!(client.workouts_between(Some(from), to).await.is_err());
        }
    }

    #[tokio::test]
    async fn an_old_time_span_is_found_without_reading_everything() {
        let server = MockServer::start().await;
        let newest: jiff::Timestamp = "2026-12-30T10:00:00Z".parse().unwrap();
        for page in 1..=60 {
            let workouts: Vec<Value> = (0..10)
                .map(|at| {
                    let back = jiff::SignedDuration::from_hours(24 * ((page - 1) * 10 + at));
                    json!({"id": page * 10 + at, "start_time": (newest - back).to_string()})
                })
                .collect();
            Mock::given(method("GET"))
                .and(query_param("page", page.to_string()))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(
                        json!({"page": page, "page_count": 60, "workouts": workouts}),
                    ),
                )
                .mount(&server)
                .await;
        }
        let client = HevyClient::new(&server.uri())
            .unwrap()
            .with_api_key("fixture-key");
        let days = |from: &'static str, to: &'static str| {
            let client = &client;
            async move { client.workouts_between(Some(from), Some(to)).await.unwrap() }
        };
        let old = days("2025-06-01T00:00:00Z", "2025-07-01T00:00:00Z").await;
        assert_eq!(old["workouts"].as_array().unwrap().len(), 30);
        assert_eq!(old["workouts"][0]["start_time"], "2025-06-30T10:00:00Z");
        assert!(server.received_requests().await.unwrap().len() < 15);
        let before = days("2020-01-01T00:00:00Z", "2020-02-01T00:00:00Z").await;
        assert_eq!(before["workouts"], json!([]));
        let many = days("2025-06-01T00:00:00Z", "2026-12-01T00:00:00Z").await;
        assert_eq!(many["workouts"].as_array().unwrap().len(), 50);
        assert!(many.get("count").is_none());
        assert_eq!(many["workouts"][0]["start_time"], "2026-11-30T10:00:00Z");
    }

    #[tokio::test]
    async fn one_set_changes_and_the_others_stay() {
        let server = MockServer::start().await;
        let set = |reps: u32| json!({"type": "normal", "weight_kg": 80.0, "reps": reps});
        Mock::given(method("GET"))
            .and(path("/v1/workouts/w"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "w", "title": "Push", "description": null,
                "start_time": "2026-12-10T10:00:00Z", "end_time": "2026-12-10T11:00:00Z",
                "exercises": [{"exercise_template_id": "A", "sets": [set(5), set(5)]}],
            })))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"workout": []})))
            .expect(1)
            .mount(&server)
            .await;
        let client = HevyClient::new(&server.uri())
            .unwrap()
            .with_api_key("fixture-key");
        let changes: super::SetChanges = serde_json::from_value(json!({"reps": 4})).unwrap();
        let emptied = serde_json::from_value::<super::SetChanges>(json!({"reps": 4, "rpe": null}));
        let clearing: super::SetChanges =
            serde_json::from_value(json!({"empty": ["rpe", "weight_kg"]})).unwrap();
        let mut stored = super::WorkoutSetInput {
            set_type: super::WorkoutSetType::Normal,
            weight_kg: Some(80.0),
            reps: Some(5),
            distance_meters: None,
            duration_seconds: None,
            custom_metric: None,
            rpe: Some(9.0),
        };
        assert!(!clearing.is_empty());
        clearing.apply(&mut stored);
        assert_eq!(
            (stored.weight_kg, stored.reps, stored.rpe),
            (None, Some(5), None)
        );
        assert!(emptied.unwrap_err().to_string().contains("`empty`"));
        client
            .update_set("w", (0, 1), &changes, true)
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        let body: Value = serde_json::from_slice(&requests[1].body).unwrap();
        let sets = &body["workout"]["exercises"][0]["sets"];
        assert_eq!(
            (&sets[0]["reps"], &sets[1]["reps"], &sets[1]["weight_kg"]),
            (&json!(5), &json!(4), &json!(80.0))
        );
        assert!(
            client
                .update_set("w", (0, 2), &changes, true)
                .await
                .is_err()
        );
        assert!(
            client
                .update_set("w", (0, 1), &super::SetChanges::default(), true)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_new_title_keeps_the_rest_of_the_workout() {
        use wiremock::matchers::body_json;
        let server = MockServer::start().await;
        let one_set = json!({"index": 0, "type": "normal", "weight_kg": 82.5, "reps": 5, "rpe": 8.5,
            "distance_meters": 1500.4, "duration_seconds": null, "custom_metric": null});
        let stored = json!({"id": "w", "title": "Push", "description": "Felt good",
            "routine_id": null, "start_time": "2026-12-10T10:00:00+00:00",
            "end_time": "2026-12-10T11:05:00+00:00", "updated_at": "x", "created_at": "x",
            "exercises": [{"index": 0, "title": "Bench", "notes": "slow", "supersets_id": 2,
                "exercise_template_id": "79D0BB3A", "sets": [one_set]}]});
        let sent = json!({"workout": {"title": "Push (light)", "description": "Felt good",
            "start_time": "2026-12-10T10:00:00+00:00", "end_time": "2026-12-10T11:05:00+00:00",
            "is_private": false,
            "exercises": [{"exercise_template_id": "79D0BB3A", "superset_id": 2, "notes": "slow",
                "sets": [{"type": "normal", "weight_kg": 82.5, "reps": 5, "distance_meters": 1500,
                    "duration_seconds": null, "custom_metric": null, "rpe": 8.5}]}]}});
        Mock::given(method("GET"))
            .and(path("/v1/workouts/w"))
            .respond_with(ResponseTemplate::new(200).set_body_json(stored))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/v1/workouts/w"))
            .and(body_json(sent))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"workout": [{"id": "w"}]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = HevyClient::new(&server.uri())
            .unwrap()
            .with_api_key("fixture-key");
        let saved = client
            .rename_workout("w", Some("Push (light)"), None, false)
            .await
            .unwrap();
        assert_eq!(saved, json!({"workout": {"id": "w", "is_private": false}}));
        assert!(client.rename_workout("w", None, None, true).await.is_err());
        for unfit in [
            json!({"exercises": null}),
            json!({"exercises": [{"exercise_template_id": "A", "sets": null}]}),
            json!({"exercises": [{"exercise_template_id": "A", "sets": [{"type": "normal", "reps": 7.5}]}]}),
        ] {
            let mut stored = json!({"title": "x", "start_time": "x", "end_time": "x"});
            stored["exercises"] = unfit["exercises"].clone();
            assert!(super::as_input(&stored).is_err(), "{stored}");
        }
    }

    #[tokio::test]
    async fn history_and_folder_requests_use_official_routes_and_queries() {
        use wiremock::matchers::body_json;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/exercise_history/fixture-template"))
            .and(header("api-key", "fixture-key"))
            .and(query_param("start_date", "2026-10-01"))
            .and(query_param("end_date", "2026-10-24"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"exercise_history": []})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/routine_folders"))
            .and(header("api-key", "fixture-key"))
            .and(query_param("page", "2"))
            .and(query_param("pageSize", "10"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"routine_folders": []})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/routine_folders/7"))
            .and(header("api-key", "fixture-key"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"routine_folder": {"id": 7}})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/routine_folders"))
            .and(header("api-key", "fixture-key"))
            .and(body_json(json!({"routine_folder": {"title": "Fixture"}})))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(json!({"routine_folder": {"id": 7}})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = HevyClient::new(&server.uri())
            .unwrap()
            .with_api_key("fixture-key");
        client
            .get_exercise_history("fixture-template", Some("2026-10-01"), Some("2026-10-24"))
            .await
            .unwrap();
        client
            .list_routine_folders(Some(2), Some(10))
            .await
            .unwrap();
        client.get_routine_folder(7).await.unwrap();
        client
            .create_routine_folder(
                &serde_json::from_value(json!({"routine_folder": {"title": "Fixture"}})).unwrap(),
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn template_search_pages_locally_and_reuses_only_the_same_keys_complete_list() {
        let server = MockServer::start().await;
        for (page, templates) in [
            (1, json!([{"id": "a", "title": "Bench press"}])),
            (
                2,
                json!([{"id": "b", "title": "Incline bench press"}, {"id": "c", "title": "Squat"}]),
            ),
        ] {
            Mock::given(method("GET"))
                .and(path("/v1/exercise_templates"))
                .and(header("api-key", "key-a"))
                .and(query_param("page", page.to_string()))
                .and(query_param("pageSize", "100"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"page_count": 2, "exercise_templates": templates})),
                )
                .expect(1)
                .mount(&server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path("/v1/exercise_templates"))
            .and(header("api-key", "key-b"))
            .and(query_param("page", "1"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"page_count": 1, "exercise_templates": []})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let shared = HevyClient::new(&server.uri()).unwrap();
        let result = shared
            .with_api_key("key-a")
            .search_exercise_templates("BENCH", Some(2), Some(1))
            .await
            .unwrap();
        assert_eq!(result["total_count"], 2);
        assert_eq!(result["page_count"], 2);
        assert_eq!(result["exercise_templates"][0]["id"], "b");
        let result = shared
            .with_api_key("key-a")
            .search_exercise_templates("squat", None, None)
            .await
            .unwrap();
        assert_eq!(result["exercise_templates"][0]["id"], "c");
        let result = shared
            .with_api_key("key-b")
            .search_exercise_templates("bench", None, None)
            .await
            .unwrap();
        assert_eq!(result["total_count"], 0);
        assert!(matches!(
            shared.search_exercise_templates("bench", None, None).await,
            Err(HevyError::ApiKeyMissing)
        ));
    }

    #[test]
    fn everyday_words_find_the_exercise() {
        let squat = json!({"title": "Squat (Barbell)", "primary_muscle_group": "quadriceps"});
        let pull = json!({"title": "Pull Up", "primary_muscle_group": "lats"});
        let bench = json!({"title": "Bench Press (Cable)", "equipment": "machine"});
        let straight = json!({"title": "Straight Arm Pulldown", "primary_muscle_group": "lats"});
        let crunch = json!({"title": "Crunch", "primary_muscle_group": "abdominals"});
        for (template, word) in [
            (&squat, "squats"),
            (&squat, "quads"),
            (&pull, "ups"),
            (&pull, "pullup"),
            (&pull, "pullups"),
            (&bench, "benchpress"),
            (&bench, "machine"),
            (&crunch, "abs"),
            (&crunch, "core"),
            (&pull, "back"),
            (&straight, "arms"),
            (&squat, "legs"),
        ] {
            assert!(template_matches(template, word), "{word}");
        }
        assert!(!template_matches(&bench, "abs"));
        assert!(!template_matches(&squat, "bench"));
    }

    #[test]
    fn a_new_workout_comes_as_one_object_that_says_if_it_is_private() {
        let made = json!({"workout": [{"id": "a"}]});
        assert_eq!(
            with_privacy(single(made, "workout"), true),
            json!({"workout": {"id": "a", "is_private": true}})
        );
        assert_eq!(
            with_privacy(json!({"id": "a"}), false),
            json!({"id": "a", "is_private": false})
        );
        for other in [
            json!({"ok": true}),
            json!({"routine": {"id": "r"}}),
            json!({"routine": []}),
        ] {
            assert_eq!(single(other.clone(), "routine"), other);
        }
        assert_eq!(
            without_nulls(json!({"date": "2026-12-29", "weight_kg": 71.4, "waist": null})),
            json!({"date": "2026-12-29", "weight_kg": 71.4})
        );
    }

    #[test]
    fn a_history_names_each_workout_once() {
        let row = |id: &str, reps: u32| {
            json!({
                "workout_id": id, "workout_title": "Push", "workout_start_time": "2026-12-01T10:00:00Z",
                "workout_end_time": "2026-12-01T11:00:00Z", "exercise_template_id": "79D0BB3A",
                "reps": reps, "set_type": "normal"
            })
        };
        let grouped =
            by_workout(json!({"exercise_history": [row("a", 8), row("a", 6), row("b", 5)]}));
        let workout = |id: &str, sets: Value| {
            json!({
                "workout_id": id, "workout_title": "Push",
                "workout_start_time": "2026-12-01T10:00:00Z", "sets": sets
            })
        };
        assert_eq!(
            grouped,
            json!({"exercise_history": [
                workout("a", json!([{"reps": 8, "type": "normal"}, {"reps": 6, "type": "normal"}])),
                workout("b", json!([{"reps": 5, "type": "normal"}])),
            ], "most_reps_set": {
                "reps": 8, "workout_id": "a", "workout_start_time": "2026-12-01T10:00:00Z"
            }})
        );
        let other = json!({"message": "x"});
        assert_eq!(by_workout(other.clone()), other);
    }

    #[test]
    fn a_history_names_the_heaviest_working_set() {
        let row = |id: &str, kind: &str, weight: Value, reps: u32| {
            json!({"workout_id": id, "workout_start_time": format!("2026-12-0{id}T10:00:00Z"),
                "set_type": kind, "weight_kg": weight, "reps": reps})
        };
        let history = by_workout(json!({"exercise_history": [
            row("4", "warmup", json!(120), 1),
            row("3", "normal", json!(100), 5),
            row("2", "normal", json!(100), 5),
            row("1", "normal", json!(100.0), 3),
        ]}));
        assert_eq!(
            history["heaviest_set"],
            json!({"weight_kg": 100, "reps": 5, "workout_id": "2",
                "workout_start_time": "2026-12-02T10:00:00Z"})
        );
        let light = by_workout(json!({"exercise_history": [row("1", "normal", Value::Null, 9)]}));
        assert!(light.get("heaviest_set").is_none());
        assert_eq!(light["most_reps_set"]["reps"], 9);
        let walk = |id: &str, metres: u32| {
            json!({"workout_id": id, "workout_start_time": format!("2026-12-0{id}T10:00:00Z"),
                "set_type": "normal", "weight_kg": 40, "reps": null, "distance_meters": metres})
        };
        let walks = by_workout(json!({"exercise_history": [walk("1", 20), walk("9", 60)]}));
        assert_eq!(walks["heaviest_set"]["distance_meters"], 60);
    }

    #[test]
    fn a_history_is_newest_first_and_names_the_best_set_without_weight() {
        let row = |day: u32, kind: &str, seconds: u32, metres: Value| {
            json!({"workout_id": day.to_string(), "set_type": kind, "duration_seconds": seconds,
                "workout_start_time": format!("2026-12-{day:02}T10:00:00Z"), "distance_meters": metres})
        };
        let plank = by_workout(json!({"exercise_history": [
            row(3, "normal", 100, Value::Null), row(17, "normal", 60, Value::Null),
            row(10, "normal", 100, Value::Null), row(11, "warmup", 300, Value::Null),
        ]}));
        let order: Vec<_> = plank["exercise_history"]
            .as_array()
            .unwrap()
            .iter()
            .map(|workout| workout["workout_id"].as_str().unwrap())
            .collect();
        assert_eq!(order, ["17", "11", "10", "3"]);
        assert_eq!(
            plank["longest_set"],
            json!({"workout_id": "3", "workout_start_time": "2026-12-03T10:00:00Z",
                "duration_seconds": 100})
        );
        let runs = by_workout(json!({"exercise_history": [
            row(3, "normal", 1500, json!(5000)), row(5, "normal", 1400, json!(5500)),
        ]}));
        assert_eq!(runs["farthest_set"]["workout_id"], "5");
        assert!(runs.get("longest_set").is_none());
    }

    #[test]
    fn a_long_history_keeps_the_latest_workouts_and_counts_the_rest() {
        let rows: Vec<Value> = (0..250)
            .map(|day| {
                let start = format!("20{:02}-01-01T10:00:00Z", day / 12);
                let start = start.replace("-01-01", &format!("-{:02}-01", day % 12 + 1));
                json!({"workout_id": day.to_string(), "workout_start_time": start, "reps": 5})
            })
            .collect();
        let history = by_workout(json!({ "exercise_history": rows }));
        let kept = history["exercise_history"].as_array().unwrap();
        assert_eq!(kept.len(), MAX_HISTORY_WORKOUTS);
        assert_eq!(kept[0]["workout_id"], "249");
        assert_eq!(kept[199]["workout_id"], "50");
        assert_eq!(history["older_workouts"], 50);
        assert!(history["note"].as_str().unwrap().contains("end_date"));

        // 09:00 in Singapore is before 02:00 in UTC, though the text sorts after it.
        let mut rows: Vec<Value> = (0..MAX_HISTORY_WORKOUTS)
            .map(|id| json!({"workout_id": id.to_string(), "workout_start_time": "2026-01-01T02:00:00Z"}))
            .collect();
        rows.push(json!({"workout_id": "sg", "workout_start_time": "2026-01-01T09:00:00+08:00"}));
        let history = by_workout(json!({ "exercise_history": rows }));
        assert_eq!(history["older_workouts"], 1);
        assert!(!history["exercise_history"].to_string().contains("sg"));
    }

    #[test]
    fn notes_are_kept_apart_and_left_out_when_not_given() {
        let mut routine = json!({"title": "Push", "exercises": [{
            "exercise_template_id": "79D0BB3A", "sets": [],
            "pinned_notes": [{"content": "a"}, {"content": "b"}]
        }]});
        let sent = |value: &Value| {
            serde_json::to_value(serde_json::from_value::<RoutineInput>(value.clone()).unwrap())
                .unwrap()
        };
        let out = sent(&routine);
        assert!(out.get("notes").is_none());
        assert_eq!(
            out["exercises"][0]["pinned_notes"],
            routine["exercises"][0]["pinned_notes"]
        );
        routine["exercises"][0]["pinned_notes"] = json!([]);
        assert_eq!(sent(&routine)["exercises"][0]["pinned_notes"], json!([]));
    }

    #[test]
    fn a_workout_time_needs_an_offset() {
        let workout = |start: &str| {
            serde_json::from_value::<WorkoutInput>(json!({
                "title": "Push", "start_time": start, "end_time": "2026-12-27T01:00:00Z",
                "is_private": false, "exercises": []
            }))
            .unwrap()
            .validate()
        };
        assert!(workout("2026-12-27T00:10:00").is_err());
        assert!(workout("2026-12-27").is_err());
        for start in [
            "2026-12-27T00:10:00+08:00",
            "2026-12-26T16:10:00Z",
            "2026-12-26T12:10:00-04:00",
        ] {
            assert!(workout(start).is_ok(), "{start}");
        }
    }

    #[test]
    fn unknown_fields_of_a_new_exercise_or_folder_are_refused() {
        let folder = json!({"routine_folder": {"title": "PPL", "colour": "red"}});
        assert!(serde_json::from_value::<CreateRoutineFolderBody>(folder).is_err());
        let exercise = json!({"exercise": {"title": "x", "exercise_type": "weight_reps", "equipment_category": "barbell", "muscle_group": "chest", "other_muscles": [], "notes": "x"}});
        let error = serde_json::from_value::<CreateExerciseTemplateBody>(exercise).unwrap_err();
        assert!(error.to_string().contains("notes"), "{error}");
    }

    #[tokio::test]
    async fn template_search_matches_words_in_any_order_and_field() {
        let server = MockServer::start().await;
        Mock::given(path("/v1/exercise_templates"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "page_count": 1,
                "exercise_templates": [{
                    "title": "Bench Press (Barbell)",
                    "secondary_muscle_groups": ["upper_back"]
                }]
            })))
            .mount(&server)
            .await;
        let client = HevyClient::new(&server.uri()).unwrap().with_api_key("key");
        for (query, hits) in [
            ("barbell bench press", 1),
            ("bench upper back", 1),
            ("bench dumbbell", 0),
        ] {
            let result = client.search_exercise_templates(query, None, None).await;
            assert_eq!(result.unwrap()["total_count"], hits, "{query}");
        }
        assert!(matches!(
            client.search_exercise_templates("(", None, None).await,
            Err(HevyError::InvalidInput(_))
        ));
    }

    #[tokio::test]
    async fn the_words_as_typed_come_first() {
        let server = MockServer::start().await;
        Mock::given(path("/v1/exercise_templates"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "page_count": 1,
                "exercise_templates": [
                    {"title": "Lateral Raise", "primary_muscle_group": "shoulders"},
                    {"title": "Crunch", "primary_muscle_group": "abdominals"},
                    {"title": "Abs Circuit", "primary_muscle_group": "other"},
                    {"title": "Pull Up", "primary_muscle_group": "lats"}
                ]
            })))
            .mount(&server)
            .await;
        let client = HevyClient::new(&server.uri()).unwrap().with_api_key("key");
        for (query, expected) in [
            ("abs", json!(["Abs Circuit", "Crunch"])),
            ("abs circuit", json!(["Abs Circuit"])),
            ("lats", json!(["Pull Up", "Lateral Raise"])),
        ] {
            let result = client.search_exercise_templates(query, None, None).await;
            let found = result.unwrap()["exercise_templates"].clone();
            let titles: Vec<&Value> = found
                .as_array()
                .unwrap()
                .iter()
                .map(|t| &t["title"])
                .collect();
            assert_eq!(json!(titles), expected, "{query}");
        }
    }

    #[tokio::test]
    async fn template_cache_expires_and_even_a_failed_creation_invalidates_only_that_key() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/exercise_templates"))
            .and(header("api-key", "key"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"page_count": 1, "exercise_templates": []})),
            )
            .expect(3)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/exercise_templates"))
            .and(header("api-key", "other"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"page_count": 1, "exercise_templates": []})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/exercise_templates"))
            .respond_with(ResponseTemplate::new(504))
            .expect(1)
            .mount(&server)
            .await;
        let client = HevyClient::new(&server.uri()).unwrap().with_api_key("key");
        client
            .search_exercise_templates("test", None, None)
            .await
            .unwrap();
        {
            let mut cache = client.templates.lock().unwrap();
            for (created, _) in cache.entries.values_mut() {
                *created = Instant::now().checked_sub(TEMPLATE_CACHE_TTL).unwrap();
            }
        }
        client
            .search_exercise_templates("test", None, None)
            .await
            .unwrap();
        let other = client.with_api_key("other");
        other
            .search_exercise_templates("test", None, None)
            .await
            .unwrap();
        client.create_exercise_template(&serde_json::from_value(json!({"exercise": {
            "title": "Fixture", "exercise_type": "weight_reps", "equipment_category": "barbell",
            "muscle_group": "chest", "other_muscles": []
        }})).unwrap()).await.unwrap_err();
        for client in [client, other] {
            client
                .search_exercise_templates("test", None, None)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn a_new_exercise_comes_back_whole_or_at_least_with_its_id() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/exercise_templates"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "new-1"})))
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/exercise_templates/new-1"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"id": "new-1", "title": "Sled"})),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        let client = HevyClient::new(&server.uri()).unwrap().with_api_key("key");
        let body = serde_json::from_value(json!({"exercise": {
            "title": "Sled", "exercise_type": "weight_reps", "equipment_category": "other",
            "muscle_group": "quadriceps", "other_muscles": []
        }}))
        .unwrap();
        let whole = client.create_exercise_template(&body).await.unwrap();
        assert_eq!(whole["title"], "Sled");
        // Now the read fails. The exercise is made all the same.
        let bare = client.create_exercise_template(&body).await.unwrap();
        assert_eq!(bare, json!({"id": "new-1"}));
    }

    #[tokio::test]
    async fn an_exercise_just_made_in_the_app_is_found() {
        let server = MockServer::start().await;
        for templates in [json!([]), json!([{"id": "n", "title": "New press"}])] {
            Mock::given(method("GET"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"page_count": 1, "exercise_templates": templates})),
                )
                .up_to_n_times(1)
                .expect(1)
                .mount(&server)
                .await;
        }
        let client = HevyClient::new(&server.uri()).unwrap().with_api_key("key");
        for (age, total) in [(0, 0), (0, 0), (30, 1)] {
            for (created, _) in client.templates.lock().unwrap().entries.values_mut() {
                *created = created.checked_sub(Duration::from_secs(age)).unwrap();
            }
            let result = client.search_exercise_templates("press", None, None).await;
            assert_eq!(result.unwrap()["total_count"], total);
        }
    }

    #[tokio::test]
    async fn template_cache_never_masks_upstream_errors_or_caches_partial_lists() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/exercise_templates"))
            .and(query_param("page", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"page_count": 2, "exercise_templates": [{"title": "bench"}]}),
            ))
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/exercise_templates"))
            .and(query_param("page", "2"))
            .respond_with(ResponseTemplate::new(429))
            .expect(2)
            .mount(&server)
            .await;
        let client = HevyClient::new(&server.uri()).unwrap().with_api_key("key");
        for _ in 0..2 {
            assert!(matches!(
                client.search_exercise_templates("bench", None, None).await,
                Err(HevyError::RateLimited)
            ));
        }
        assert!(client.templates.lock().unwrap().entries.is_empty());
    }

    #[tokio::test]
    async fn a_read_without_data_is_an_error() {
        for body in ["", "null", "[]", "7"] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .mount(&server)
                .await;
            let client = HevyClient::new(&server.uri()).unwrap().with_api_key("key");
            let answer = client.get_json("v1/workouts", Vec::new()).await;
            assert!(
                matches!(answer, Err(HevyError::InvalidJson(_))),
                "{body}: {answer:?}"
            );
        }
    }

    #[tokio::test]
    async fn empty_non_final_template_pages_are_errors_and_not_cached() {
        let server = MockServer::start().await;
        for (page, templates) in [(1, json!([{"title": "Bench"}])), (2, json!([]))] {
            Mock::given(method("GET"))
                .and(path("/v1/exercise_templates"))
                .and(query_param("page", page.to_string()))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"page_count": 3, "exercise_templates": templates})),
                )
                .expect(2)
                .mount(&server)
                .await;
        }
        let client = HevyClient::new(&server.uri()).unwrap().with_api_key("key");
        for _ in 0..2 {
            assert!(matches!(
                client.search_exercise_templates("bench", None, None).await,
                Err(HevyError::InvalidResponse(_))
            ));
        }
        assert!(client.templates.lock().unwrap().entries.is_empty());
    }

    #[tokio::test]
    async fn oversized_template_lists_are_not_retained() {
        let server = MockServer::start().await;
        Mock::given(method("GET")).and(path("/v1/exercise_templates"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"page_count": 1, "exercise_templates": [{"title": "Bench", "notes": "x".repeat(TEMPLATE_CACHE_BYTES)}]})))
            .expect(2).mount(&server).await;
        let client = HevyClient::new(&server.uri()).unwrap().with_api_key("key");
        for _ in 0..2 {
            let result = client
                .search_exercise_templates("bench", None, None)
                .await
                .unwrap();
            assert_eq!(result["total_count"], 1);
        }
        assert!(client.templates.lock().unwrap().entries.is_empty());
    }

    #[tokio::test]
    async fn template_cache_retains_a_bounded_number_of_keys() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/exercise_templates"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"page_count": 1, "exercise_templates": []})),
            )
            .expect(u64::try_from(TEMPLATE_CACHE_KEYS + 1).unwrap())
            .mount(&server)
            .await;
        let client = HevyClient::new(&server.uri()).unwrap();
        for key in 0..=TEMPLATE_CACHE_KEYS {
            client
                .with_api_key(&format!("key-{key}"))
                .search_exercise_templates("bench", None, None)
                .await
                .unwrap();
        }
        assert!(client.templates.lock().unwrap().entries.len() <= TEMPLATE_CACHE_KEYS);
    }

    #[tokio::test]
    async fn a_page_after_the_last_one_is_no_wrong_id() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let client = HevyClient::new(&server.uri())
            .unwrap()
            .with_api_key("test-hevy-key");
        let page = client.list_body_measurements(Some(2), None).await;
        assert!(
            page.unwrap_err()
                .to_string()
                .contains("there is no such page")
        );
        let page = client.list_pinned_notes(None, Some(2), None).await;
        assert!(
            page.unwrap_err()
                .to_string()
                .contains("there is no such page")
        );
        let routine = client.get_routine("none").await;
        assert!(matches!(routine, Err(HevyError::NotFound)));
    }

    #[tokio::test]
    async fn list_workouts_uses_api_key_and_official_query_names() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/workouts"))
            .and(header("api-key", "test-hevy-key"))
            .and(query_param("page", "2"))
            .and(query_param("pageSize", "10"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "page": 2,
                "page_count": 3,
                "workouts": [{"id": "workout-1", "title": "Leg Day"}]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = HevyClient::new(&server.uri())
            .unwrap()
            .with_api_key("test-hevy-key");
        let response = client.list_workouts(Some(2), Some(10)).await.unwrap();

        assert_eq!(response["workouts"][0]["id"], "workout-1");
    }

    #[tokio::test]
    async fn oversized_page_size_is_clamped_and_noted_not_refused() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/workouts"))
            .and(query_param("page", "1"))
            .and(query_param("pageSize", "10"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "page": 1,
                "page_count": 9,
                "workouts": [{"id": "workout-1"}]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = HevyClient::new(&server.uri())
            .unwrap()
            .with_api_key("test-hevy-key");
        let response = client.list_workouts(Some(1), Some(50)).await.unwrap();

        assert_eq!(response["workouts"][0]["id"], "workout-1");
        let note = response[PAGINATION_NOTE_KEY].as_str().unwrap();
        assert!(note.contains("page_size 50"), "{note}");
        assert!(note.contains("maximum of 10"), "{note}");
        assert!(note.contains("page_count"), "{note}");
    }

    #[tokio::test]
    async fn in_range_paging_carries_no_note() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/body_measurements"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "page": 1,
                "page_count": 1,
                "body_measurements": []
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = HevyClient::new(&server.uri())
            .unwrap()
            .with_api_key("test-hevy-key");
        let response = client
            .list_body_measurements(Some(1), Some(10))
            .await
            .unwrap();

        assert!(response.get(PAGINATION_NOTE_KEY).is_none());
    }

    #[test]
    fn pagination_clamps_every_bound() {
        assert_eq!(
            pagination(None, None, MAX_STANDARD_PAGE_SIZE),
            Paging {
                page: 1,
                page_size: DEFAULT_PAGE_SIZE,
                note: None
            }
        );
        let zero = pagination(Some(0), Some(0), MAX_STANDARD_PAGE_SIZE);
        assert_eq!((zero.page, zero.page_size), (1, 1));
        let note = zero.note.unwrap();
        assert!(note.contains("page 0"), "{note}");
        assert!(note.contains("page_size 0"), "{note}");
        let big = pagination(Some(3), Some(500), MAX_TEMPLATE_PAGE_SIZE);
        assert_eq!((big.page, big.page_size), (3, MAX_TEMPLATE_PAGE_SIZE));
        assert!(big.note.unwrap().contains("page_count"));
        let at_max = pagination(
            Some(2),
            Some(MAX_STANDARD_PAGE_SIZE),
            MAX_STANDARD_PAGE_SIZE,
        );
        assert_eq!(at_max.note, None);
    }

    #[tokio::test]
    async fn user_info_uses_first_party_endpoint() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/user/info"))
            .and(header("api-key", "test-hevy-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {"id": "hevy-user", "name": "Alice"}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = HevyClient::new(&server.uri())
            .unwrap()
            .with_api_key("test-hevy-key");
        let response = client.user_info().await.unwrap();

        assert_eq!(response["data"]["id"], "hevy-user");
    }

    #[tokio::test]
    async fn redirects_are_errors_and_never_forward_the_key() {
        let server = MockServer::start().await;
        let target = MockServer::start().await;
        Mock::given(path("/v1/routine_folders"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", target.uri()))
            .mount(&server)
            .await;
        let client = HevyClient::new(&server.uri()).unwrap().with_api_key("key");
        let body = serde_json::from_value(json!({"routine_folder": {"title": "Fixture"}})).unwrap();
        assert!(matches!(
            client.create_routine_folder(&body).await,
            Err(HevyError::Upstream { status: 302, .. })
        ));
        assert!(target.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn missing_key_is_structured_and_does_not_block_construction() {
        let client = HevyClient::new("https://api.hevyapp.com").unwrap();
        let error = client.list_workouts(None, None).await.unwrap_err();
        assert_eq!(error.code(), "hevy_api_key_missing");
        assert_eq!(error.to_string(), "hevy_api_key_missing");
    }

    #[test]
    fn rejects_a_base_url_that_is_not_absolute_http() {
        for url in ["api.hevyapp.com", "ftp://api.hevyapp.com"] {
            assert!(HevyClient::new(url).is_err(), "{url}");
        }
    }

    #[test]
    fn debug_redacts_api_key() {
        let client = HevyClient::new("https://api.hevyapp.com")
            .unwrap()
            .with_api_key("never-print-this-key");
        let debug = format!("{client:?}");
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("never-print-this-key"));
    }

    #[test]
    fn a_date_must_exist() {
        for date in ["2024-02-29", "2000-02-29", "2026-12-31", "2026-04-30"] {
            assert!(validate_date(date).is_ok(), "{date}");
        }
        for date in [
            "2026-02-29",
            "1900-02-29",
            "2026-04-31",
            "2026-13-01",
            "2026-00-10",
            "2026-01-00",
        ] {
            let error = validate_date(date).unwrap_err().to_string();
            assert!(error.contains(date), "{error}");
        }
        assert!(validate_day_of("2026-04-30T10:00:00Z", "since").is_ok());
        assert!(validate_day_of(" 2026-04-30T10:00:00Z", "since").is_ok());
        for value in ["2026-04-31T10:00:00Z", "garbage", "", "2026-04-3é"] {
            assert!(validate_day_of(value, "since").is_err(), "{value}");
        }
    }

    #[test]
    fn write_inputs_reject_unknown_fields() {
        let create = |field: &str| {
            serde_json::from_value::<BodyMeasurementInput>(json!({"date": "2026-10-24", field: 80}))
        };
        assert_eq!(create("waist").unwrap().measurements.waist, Some(80.0));
        let error = create("waist_cm").unwrap_err().to_string();
        assert!(
            error.contains("`waist_cm`") && error.contains("`waist`"),
            "{error}"
        );
        assert!(serde_json::from_value::<BodyMeasurementInput>(json!({"waist": 80})).is_err());
        assert!(
            serde_json::from_value::<UpdateBodyMeasurementInput>(json!({"waist_cm": 80})).is_err()
        );
        assert!(
            serde_json::from_value::<WorkoutSetInput>(json!({"type": "normal", "weight": 80}))
                .is_err()
        );
        let schema = json!(schemars::schema_for!(BodyMeasurementInput));
        assert_eq!(schema["additionalProperties"], false);
    }

    #[test]
    fn workout_validation_rejects_unofficial_rpe() {
        let mut workout = WorkoutInput {
            title: "Test".to_owned(),
            description: None,
            start_time: "2026-08-17T10:00:00Z".to_owned(),
            end_time: "2026-08-17T11:00:00Z".to_owned(),
            is_private: true,
            exercises: vec![WorkoutExerciseInput {
                exercise_template_id: "D04AC939".to_owned(),
                superset_id: None,
                notes: None,
                pinned_notes: None,
                sets: vec![WorkoutSetInput {
                    set_type: WorkoutSetType::Normal,
                    weight_kg: Some(100.0),
                    reps: Some(5),
                    distance_meters: None,
                    duration_seconds: None,
                    custom_metric: None,
                    rpe: Some(8.2),
                }],
            }],
        };

        assert!(workout.validate().is_err());

        workout.exercises[0].sets[0].rpe = Some(8.5);
        for (end, fits) in [
            ("2026-08-17T11:00:00Z", true),
            // Later, although the clock shows less.
            ("2026-08-17T05:00:00-06:00", true),
            ("2026-08-17T11:00:00+08:00", false),
            ("2026-08-17T00:30:00Z", false),
        ] {
            workout.end_time = end.to_owned();
            assert_eq!(workout.validate().is_ok(), fits, "{end}");
        }
    }
}
