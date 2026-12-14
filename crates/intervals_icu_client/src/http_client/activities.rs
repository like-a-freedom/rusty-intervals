//! Activity endpoints.
//!
//! Methods that operate on a single activity, the activity stream, the activity
//! store and search surface. Also owns two free helpers used by
//! [`get_best_efforts`](super::ReqwestIntervalsClient::get_best_efforts):
//! [`extract_available_streams`] and [`annotate_best_efforts_payload`].
//!
//! Submodule methods are named with a `fetch_` prefix to avoid a name
//! collision with the trait-method dispatchers in the
//! `impl IntervalsClient for ReqwestIntervalsClient` block in [`super`].

use crate::http_client::ReqwestIntervalsClient;
use crate::{ActivityMessage, IntervalsError, Result, ValidationError};
use chrono::{Duration, Utc};

mod best_efforts;

#[cfg(test)]
pub(super) use best_efforts::{annotate_best_efforts_payload, extract_available_streams};

/// Duration/intensity filters for the interval-search endpoint.
///
/// Bundles the flat query parameters so the internal fetch stays within
/// argument limits; the public `IntervalsClient::search_intervals` keeps
/// its flat signature and builds this struct at the call site.
#[derive(Debug, Clone, Default)]
pub(crate) struct IntervalSearchFilters {
    pub(crate) min_secs: u32,
    pub(crate) max_secs: u32,
    pub(crate) min_intensity: u32,
    pub(crate) max_intensity: u32,
    pub(crate) interval_type: Option<String>,
    pub(crate) min_reps: Option<u32>,
    pub(crate) max_reps: Option<u32>,
    pub(crate) limit: Option<u32>,
}

impl ReqwestIntervalsClient {
    pub(crate) async fn fetch_athlete_activity(
        &self,
        activity_id: &str,
    ) -> Result<Option<crate::ActivitySummary>> {
        crate::utils::validate_single_activity_id(activity_id)?;
        let url = self.api_url(&["athlete", &self.athlete_id, "activities", activity_id]);
        let activities: Vec<crate::ActivitySummary> = self
            .execute_json(self.request(reqwest::Method::GET, &url))
            .await?;
        Ok(activities.into_iter().find(|row| row.id == activity_id))
    }
    /// Fetch the recent activities list, optionally bounded by `days_back` and `limit`.
    pub(crate) async fn fetch_recent_activities(
        &self,
        limit: Option<u32>,
        days_back: Option<i32>,
    ) -> Result<Vec<crate::ActivitySummary>> {
        let url = self.api_url(&["athlete", &self.athlete_id, "activities"]);
        let today = Utc::now().date_naive();
        let oldest = today - Duration::days(i64::from(days_back.unwrap_or(7)));

        let pairs = crate::utils::QueryBuilder::new()
            .add("oldest", oldest)
            .add("newest", today)
            .add_opt("limit", limit)
            .build_owned();
        let qp: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (*k, v.as_str())).collect();

        self.execute_json(self.request(reqwest::Method::GET, &url).query(&qp))
            .await
    }

    /// Fetch the full JSON payload for a single activity by id.
    pub(crate) async fn fetch_activity_details(
        &self,
        activity_id: &str,
    ) -> Result<serde_json::Value> {
        let url = format!("{}/api/v1/activity/{}", self.base_url, activity_id);
        self.execute_json(self.request(reqwest::Method::GET, &url))
            .await
    }

    /// Fetch the message thread attached to a single activity.
    pub(crate) async fn fetch_activity_messages(
        &self,
        activity_id: &str,
    ) -> Result<Vec<ActivityMessage>> {
        let url = format!("{}/api/v1/activity/{}/messages", self.base_url, activity_id);
        self.execute_json(self.request(reqwest::Method::GET, &url))
            .await
    }

    /// Append a message (comment) to a single activity.
    pub(crate) async fn fetch_send_activity_message(
        &self,
        activity_id: &str,
        content: &str,
    ) -> Result<serde_json::Value> {
        crate::utils::validate_single_activity_id(activity_id)?;
        let trimmed = content.trim();
        if trimmed.is_empty() {
            return Err(IntervalsError::Validation(ValidationError::InvalidFormat {
                field: "content".to_string(),
                value: "message content must not be empty".to_string(),
            }));
        }
        let url = format!("{}/api/v1/activity/{}/messages", self.base_url, activity_id);
        let payload = serde_json::json!({ "content": trimmed });
        self.execute_json(self.request(reqwest::Method::POST, &url).json(&payload))
            .await
    }

    /// Fetch a sampled activity stream. When `streams` is omitted, the server returns the default set.
    pub(crate) async fn fetch_activity_streams(
        &self,
        activity_id: &str,
        streams: Option<Vec<String>>,
    ) -> Result<serde_json::Value> {
        let url = format!("{}/api/v1/activity/{}/streams", self.base_url, activity_id);
        let mut pairs: Vec<(&str, String)> = Vec::new();
        if let Some(s) = streams {
            pairs.push(("types", s.join(",")));
        }
        let qp: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        self.execute_json(self.request(reqwest::Method::GET, &url).query(&qp))
            .await
    }

    /// Fetch the structured intervals of a single activity.
    pub(crate) async fn fetch_activity_intervals(
        &self,
        activity_id: &str,
    ) -> Result<serde_json::Value> {
        let url = format!(
            "{}/api/v1/activity/{}/intervals",
            self.base_url, activity_id
        );
        self.execute_json(self.request(reqwest::Method::GET, &url))
            .await
    }

    /// Search activities by free-text query, optionally bounded by `limit`.
    pub(crate) async fn fetch_search_activities(
        &self,
        query: &str,
        limit: Option<u32>,
    ) -> Result<Vec<crate::ActivitySummary>> {
        if query.trim().is_empty() {
            return Err(IntervalsError::Validation(ValidationError::InvalidFormat {
                field: "query".to_string(),
                value: "query must not be empty".to_string(),
            }));
        }
        let url = format!(
            "{}/api/v1/athlete/{}/activities/search",
            self.base_url, self.athlete_id
        );
        let mut pairs: Vec<(&str, String)> = vec![("q", query.to_string())];
        if let Some(l) = limit {
            pairs.push(("limit", l.to_string()));
        }
        let qp: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        self.execute_json(self.request(reqwest::Method::GET, &url).query(&qp))
            .await
    }

    /// Search activities by free-text query and return the full JSON payload.
    pub(crate) async fn fetch_search_activities_full(
        &self,
        query: &str,
        limit: Option<u32>,
    ) -> Result<serde_json::Value> {
        if query.trim().is_empty() {
            return Err(IntervalsError::Validation(ValidationError::InvalidFormat {
                field: "query".to_string(),
                value: "query must not be empty".to_string(),
            }));
        }
        let url = format!(
            "{}/api/v1/athlete/{}/activities/search-full",
            self.base_url, self.athlete_id
        );
        let mut pairs: Vec<(&str, String)> = vec![("q", query.to_string())];
        if let Some(l) = limit {
            pairs.push(("limit", l.to_string()));
        }
        let qp: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        self.execute_json(self.request(reqwest::Method::GET, &url).query(&qp))
            .await
    }

    /// Fetch the activities list as a CSV string.
    pub(crate) async fn fetch_activities_csv(&self) -> Result<String> {
        let url = format!(
            "{}/api/v1/athlete/{}/activities.csv",
            self.base_url, self.athlete_id
        );
        self.execute_text(self.request(reqwest::Method::GET, &url))
            .await
    }

    /// Update an activity in place. The server merges the supplied `fields` JSON.
    pub(crate) async fn fetch_update_activity(
        &self,
        activity_id: &str,
        fields: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        crate::utils::validate_single_activity_id(activity_id)?;
        let url = format!("{}/api/v1/activity/{}", self.base_url, activity_id);
        self.execute_json(self.request(reqwest::Method::PUT, &url).json(fields))
            .await
    }

    /// Delete an activity by id.
    pub(crate) async fn fetch_delete_activity(&self, activity_id: &str) -> Result<()> {
        let url = format!("{}/api/v1/activity/{}", self.base_url, activity_id);
        self.execute_empty(self.request(reqwest::Method::DELETE, &url))
            .await
    }

    /// Fetch activities that occurred close to a given activity.
    pub(crate) async fn fetch_activities_around(
        &self,
        activity_id: &str,
        limit: Option<u32>,
        route_id: Option<i64>,
    ) -> Result<serde_json::Value> {
        let url = self.api_url(&["athlete", &self.athlete_id, "activities-around"]);
        let mut pairs: Vec<(&str, String)> = Vec::new();
        pairs.push(("activity_id", activity_id.to_string()));
        if let Some(l) = limit {
            pairs.push(("limit", l.to_string()));
        }
        if let Some(r) = route_id {
            pairs.push(("route_id", r.to_string()));
        }
        let qp: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        self.execute_json(self.request(reqwest::Method::GET, &url).query(&qp))
            .await
    }

    /// Fetch the gap histogram for a single activity.
    pub(crate) async fn fetch_gap_histogram(&self, activity_id: &str) -> Result<serde_json::Value> {
        let url = format!(
            "{}/api/v1/activity/{}/gap-histogram",
            self.base_url, activity_id
        );
        self.execute_json(self.request(reqwest::Method::GET, &url))
            .await
    }

    /// Search intervals matching duration/intensity filters across the activity history.
    pub(crate) async fn fetch_search_intervals(
        &self,
        filters: IntervalSearchFilters,
    ) -> Result<serde_json::Value> {
        let url = self.api_url(&["athlete", &self.athlete_id, "activities", "interval-search"]);
        let pairs = crate::utils::QueryBuilder::new()
            .add("minSecs", filters.min_secs)
            .add("maxSecs", filters.max_secs)
            .add("minIntensity", filters.min_intensity)
            .add("maxIntensity", filters.max_intensity)
            .add_opt("type", filters.interval_type.as_ref())
            .add_opt("minReps", filters.min_reps)
            .add_opt("maxReps", filters.max_reps)
            .add_opt("limit", filters.limit)
            .build_owned();
        let qp: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        self.execute_json(self.request(reqwest::Method::GET, &url).query(&qp))
            .await
    }

    /// Fetch the power histogram for a single activity.
    pub(crate) async fn fetch_power_histogram(
        &self,
        activity_id: &str,
    ) -> Result<serde_json::Value> {
        let url = format!(
            "{}/api/v1/activity/{}/power-histogram",
            self.base_url, activity_id
        );
        self.execute_json(self.request(reqwest::Method::GET, &url))
            .await
    }

    /// Fetch the heart-rate histogram for a single activity.
    pub(crate) async fn fetch_hr_histogram(&self, activity_id: &str) -> Result<serde_json::Value> {
        let url = format!(
            "{}/api/v1/activity/{}/hr-histogram",
            self.base_url, activity_id
        );
        self.execute_json(self.request(reqwest::Method::GET, &url))
            .await
    }

    /// Fetch the pace histogram for a single activity.
    pub(crate) async fn fetch_pace_histogram(
        &self,
        activity_id: &str,
    ) -> Result<serde_json::Value> {
        let url = format!(
            "{}/api/v1/activity/{}/pace-histogram",
            self.base_url, activity_id
        );
        self.execute_json(self.request(reqwest::Method::GET, &url))
            .await
    }
}
