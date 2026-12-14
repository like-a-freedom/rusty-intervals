use crate::http_client::ReqwestIntervalsClient;
use crate::{BestEffortsOptions, IntervalsError, Result, ValidationError};

impl ReqwestIntervalsClient {
    /// Fetch the best-efforts payload for an activity.
    ///
    /// The server accepts different combinations of `stream`, `duration`, and `distance`.
    /// When `options` is `Some`, validate that a `stream` plus a `duration` or `distance` is
    /// present, send the request, and annotate the response with the resolved stream.
    /// When `options` is `None`, try a fixed ladder of `(stream, duration|distance)` pairs and
    /// fall back to streams detected via `fetch_activity_streams`.
    pub(crate) async fn fetch_best_efforts(
        &self,
        activity_id: &str,
        options: Option<BestEffortsOptions>,
    ) -> Result<serde_json::Value> {
        let url = format!(
            "{}/api/v1/activity/{}/best-efforts",
            self.base_url, activity_id
        );

        if let Some(options) = options {
            validate_options(&options)?;
            let query = build_query(&options);
            let stream = options.stream.as_deref();
            let value = self
                .execute_json(self.request(reqwest::Method::GET, &url).query(&query))
                .await?;
            return Ok(annotate_best_efforts_payload(value, stream));
        }

        if let Some(value) = self.try_default_attempts(&url).await? {
            return Ok(value);
        }

        let streams_payload = self.fetch_activity_streams(activity_id, None).await;
        let streams = match streams_payload {
            Ok(payload) => payload,
            Err(IntervalsError::NotFound(_)) => {
                return Err(IntervalsError::Validation(ValidationError::InvalidFormat {
                    field: "activity".to_string(),
                    value: "activity has no streams".to_string(),
                }));
            }
            Err(error) => return Err(error),
        };
        let available_streams = extract_available_streams(&streams);
        let candidates = detect_stream_candidates(&available_streams);

        for candidate in &candidates {
            if let Some(value) = self.try_candidate_attempts(&url, candidate).await? {
                return Ok(value);
            }
        }

        Err(IntervalsError::Validation(ValidationError::InvalidFormat {
            field: "parameters".to_string(),
            value: "no suitable best efforts parameters found".to_string(),
        }))
    }

    async fn try_default_attempts(&self, url: &str) -> Result<Option<serde_json::Value>> {
        let attempts = [
            vec![("stream", "power"), ("duration", "60")],
            vec![("stream", "power"), ("distance", "1000")],
            vec![("stream", "power"), ("duration", "300")],
        ];

        for params in &attempts {
            let query: Vec<(&str, &str)> =
                params.iter().map(|(key, value)| (*key, *value)).collect();
            let (response, method) = self
                .execute_raw_with_method(self.request(reqwest::Method::GET, url).query(&query))
                .await?;
            if response.status().is_success() {
                let value = response.json().await?;
                let stream = params
                    .iter()
                    .find(|(key, _)| *key == "stream")
                    .map(|(_, value)| *value);
                return Ok(Some(annotate_best_efforts_payload(value, stream)));
            }
            if response.status().as_u16() != 422 {
                return Err(self
                    .error_from_response_with_method(response, &method)
                    .await);
            }
        }
        Ok(None)
    }

    async fn try_candidate_attempts(
        &self,
        url: &str,
        candidate: &str,
    ) -> Result<Option<serde_json::Value>> {
        let parameter_sets = [
            vec![("stream", candidate), ("duration", "60")],
            vec![("stream", candidate), ("distance", "1000")],
            vec![("stream", candidate), ("duration", "300")],
        ];
        let mut extended_parameter_sets: Vec<Vec<(&str, &str)>> = parameter_sets.to_vec();
        extended_parameter_sets.push(vec![("stream", candidate), ("count", "8")]);
        extended_parameter_sets.push(vec![("stream", candidate)]);

        for params in parameter_sets.iter().chain(extended_parameter_sets.iter()) {
            let query: Vec<(&str, &str)> =
                params.iter().map(|(key, value)| (*key, *value)).collect();
            let (response, method) = self
                .execute_raw_with_method(self.request(reqwest::Method::GET, url).query(&query))
                .await?;
            if response.status().is_success() {
                let value = response.json().await?;
                let stream = params
                    .iter()
                    .find(|(key, _)| *key == "stream")
                    .map(|(_, value)| *value);
                return Ok(Some(annotate_best_efforts_payload(value, stream)));
            }
            let status_code = response.status().as_u16();
            if status_code == 422 || status_code == 404 {
                if let Ok(text) = response.text().await {
                    tracing::trace!(
                        "best-efforts returned {} for stream={} params={:?} body={}",
                        status_code,
                        candidate,
                        params,
                        text
                    );
                }
                continue;
            }
            return Err(self
                .error_from_response_with_method(response, &method)
                .await);
        }
        Ok(None)
    }
}

fn validate_options(options: &BestEffortsOptions) -> Result<()> {
    if options.stream.is_none() {
        return Err(IntervalsError::Validation(ValidationError::InvalidFormat {
            field: "stream".to_string(),
            value: "missing stream in best-efforts options".to_string(),
        }));
    }
    if options.duration.is_none() && options.distance.is_none() {
        return Err(IntervalsError::Validation(ValidationError::InvalidFormat {
            field: "duration/distance".to_string(),
            value: "missing duration or distance in best-efforts options".to_string(),
        }));
    }
    Ok(())
}

fn build_query(options: &BestEffortsOptions) -> Vec<(&str, String)> {
    let mut query = Vec::new();
    if let Some(stream) = options.stream.as_deref() {
        query.push(("stream", stream.to_string()));
    }
    if let Some(duration) = options.duration {
        query.push(("duration", duration.to_string()));
    }
    if let Some(distance) = options.distance {
        query.push(("distance", distance.to_string()));
    }
    if let Some(count) = options.count {
        query.push(("count", count.to_string()));
    }
    if let Some(min_value) = options.min_value {
        query.push(("minValue", min_value.to_string()));
    }
    if let Some(exclude_intervals) = options.exclude_intervals {
        query.push((
            "excludeIntervals",
            if exclude_intervals { "true" } else { "false" }.to_string(),
        ));
    }
    if let Some(start_index) = options.start_index {
        query.push(("startIndex", start_index.to_string()));
    }
    if let Some(end_index) = options.end_index {
        query.push(("endIndex", end_index.to_string()));
    }
    query
}

fn detect_stream_candidates(available_streams: &[String]) -> Vec<String> {
    let preferred = [
        "power",
        "watts",
        "hr",
        "heartrate",
        "pace",
        "speed",
        "distance",
    ];
    let mut ordered_streams = Vec::new();
    for candidate in preferred {
        if available_streams
            .iter()
            .any(|available| available == candidate)
        {
            ordered_streams.push(candidate.to_string());
        }
    }
    for stream in available_streams {
        if !ordered_streams.contains(stream) {
            ordered_streams.push(stream.clone());
        }
    }
    ordered_streams
}

/// Extract available stream names from a JSON response.
pub(in crate::http_client) fn extract_available_streams(json: &serde_json::Value) -> Vec<String> {
    let mut available_streams = Vec::new();

    if let Some(stream_value) = json.get("streams") {
        if let Some(object) = stream_value.as_object() {
            available_streams.extend(object.keys().cloned());
        } else if let Some(items) = stream_value.as_array() {
            for item in items {
                if let Some(object) = item.as_object() {
                    if let Some(name) = object.get("name").and_then(|value| value.as_str()) {
                        available_streams.push(name.to_string());
                    } else if let Some(stream_type) =
                        object.get("type").and_then(|value| value.as_str())
                    {
                        available_streams.push(stream_type.to_string());
                    }
                }
            }
        }
    } else if let Some(items) = json.as_array() {
        for item in items {
            if let Some(object) = item.as_object() {
                if let Some(name) = object.get("name").and_then(|value| value.as_str())
                    && !name.is_empty()
                {
                    available_streams.push(name.to_string());
                } else if let Some(stream_type) =
                    object.get("type").and_then(|value| value.as_str())
                {
                    available_streams.push(stream_type.to_string());
                }
            }
        }
    } else if let Some(object) = json.as_object() {
        for (key, value) in object {
            if value.is_array() {
                available_streams.push(key.clone());
            }
        }
    }

    available_streams
}

/// Annotate a best-efforts payload with the `stream` it was fetched for.
pub(in crate::http_client) fn annotate_best_efforts_payload(
    mut value: serde_json::Value,
    stream: Option<&str>,
) -> serde_json::Value {
    let Some(stream) = stream else {
        return value;
    };

    if let Some(object) = value.as_object_mut()
        && !object.contains_key("stream")
    {
        object.insert("stream".to_string(), serde_json::json!(stream));
    }

    value
}
