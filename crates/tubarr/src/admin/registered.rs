//! Register videos for playback through a configured list of egresses.

use std::collections::HashSet;

use axum::{
    Json,
    extract::{FromRequest, Path, Query, Request, State, rejection::QueryRejection},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};

use super::{AdminError, Authorized, paging::Page};
use crate::{
    AppState,
    arr::push::rfc3339,
    egress::{EgressName, EgressStatus},
    resolver::is_video_id,
    store::{NewRegistration, Registration, unix_now},
};

const BULK_LIMIT: usize = 1000;

#[derive(Deserialize)]
pub(super) struct ListQuery {
    limit: Option<i64>,
    offset: Option<i64>,
}

#[derive(Serialize)]
pub(super) struct RegistrationPage {
    items: Vec<RegistrationView>,
    total: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RegistrationBody {
    egress: Vec<String>,
    label: Option<String>,
    expires_at: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BulkPut {
    video_id: String,
    egress: Vec<String>,
    label: Option<String>,
    expires_at: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BulkBody {
    #[serde(default)]
    put: Vec<BulkPut>,
    #[serde(default)]
    delete: Vec<String>,
}

#[derive(Serialize)]
pub(super) struct RegistrationView {
    video_id: String,
    egress: Vec<EgressName>,
    label: Option<String>,
    expires_at: Option<String>,
    created_at: String,
    updated_at: String,
}

impl From<Registration> for RegistrationView {
    fn from(r: Registration) -> Self {
        Self {
            video_id: r.video_id,
            egress: r.egress,
            label: r.label,
            expires_at: r.expires_at.map(rfc3339),
            created_at: rfc3339(r.created_at),
            updated_at: rfc3339(r.updated_at),
        }
    }
}

#[derive(Serialize)]
pub(super) struct BulkResult {
    put: u64,
    deleted: u64,
}

pub(super) async fn list(
    _: Authorized,
    State(state): State<AppState>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Json<RegistrationPage>, AdminError> {
    let Query(query) = query.map_err(|_| invalid("limit and offset must be integers"))?;
    let page = Page::new(query.limit, query.offset)?;
    let (items, total) = state.db.registrations(page.limit, page.offset).await?;
    Ok(Json(RegistrationPage {
        items: items.into_iter().map(RegistrationView::from).collect(),
        total,
    }))
}

pub(super) async fn put(
    _: Authorized,
    State(state): State<AppState>,
    Path(video_id): Path<String>,
    request: Request,
) -> Result<Json<RegistrationView>, AdminError> {
    check_id(&video_id).map_err(invalid)?;
    let Json(body) = Json::<RegistrationBody>::from_request(request, &state)
        .await
        .map_err(|_| invalid("invalid registration body"))?;
    let registration = body
        .validate(&video_id, &state.egresses.names(), unix_now())
        .map_err(invalid)?;
    Ok(Json(
        state.db.save_registration(&registration).await?.into(),
    ))
}

pub(super) async fn delete(
    _: Authorized,
    State(state): State<AppState>,
    Path(video_id): Path<String>,
) -> Result<StatusCode, AdminError> {
    check_id(&video_id).map_err(invalid)?;
    let dir = state.config.play_index_dir();
    if state
        .db
        .delete_registration_at(&video_id, Some(&dir))
        .await?
    {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(AdminError::NotFound)
    }
}

pub(super) async fn bulk(
    _: Authorized,
    State(state): State<AppState>,
    request: Request,
) -> Result<Json<BulkResult>, AdminError> {
    let Json(body) = Json::<BulkBody>::from_request(request, &state)
        .await
        .map_err(|_| invalid("invalid bulk registration body"))?;
    if body.put.len() + body.delete.len() > BULK_LIMIT {
        return Err(invalid("a bulk call holds at most 1000 items"));
    }
    let names = state.egresses.names();
    let now = unix_now();
    let mut put = Vec::with_capacity(body.put.len());
    for BulkPut {
        video_id,
        egress,
        label,
        expires_at,
    } in body.put
    {
        let registration = RegistrationBody {
            egress,
            label,
            expires_at,
        };
        let validated = check_id(&video_id)
            .and_then(|()| registration.validate(&video_id, &names, now))
            .map_err(|e| invalid(format!("{video_id}: {e}")))?;
        put.push(validated);
    }
    for id in &body.delete {
        check_id(id).map_err(|e| invalid(format!("{id}: {e}")))?;
    }
    let dir = state.config.play_index_dir();
    let (put, deleted) = state
        .db
        .apply_registrations_at(&put, &body.delete, Some(&dir))
        .await?;
    Ok(Json(BulkResult { put, deleted }))
}

pub(super) async fn egress(
    _: Authorized,
    State(state): State<AppState>,
) -> Json<Vec<EgressStatus>> {
    Json(state.egresses.status())
}

fn invalid(message: impl Into<String>) -> AdminError {
    AdminError::Invalid(message.into())
}

fn check_id(video_id: &str) -> Result<(), String> {
    if is_video_id(video_id) {
        Ok(())
    } else {
        Err("not a YouTube video id".into())
    }
}

impl RegistrationBody {
    fn validate(
        self,
        video_id: &str,
        names: &[EgressName],
        now: i64,
    ) -> Result<NewRegistration, String> {
        if self.egress.is_empty() {
            return Err("egress must name at least one egress".into());
        }
        let mut seen = HashSet::new();
        for name in &self.egress {
            if !seen.insert(name) {
                return Err(format!("egress names {name} more than once"));
            }
        }
        let egress = self
            .egress
            .iter()
            .map(|name| {
                names
                    .iter()
                    .find(|candidate| candidate.as_str() == name)
                    .cloned()
                    .ok_or_else(|| format!("unknown egress {name}"))
            })
            .collect::<Result<_, _>>()?;
        if self
            .label
            .as_ref()
            .is_some_and(|label| label.chars().count() > 200)
        {
            return Err("label is longer than 200 characters".into());
        }
        let expires_at = self
            .expires_at
            .map(|raw| {
                let at = raw
                    .parse::<jiff::Timestamp>()
                    .map_err(|_| "expires_at is not an RFC3339 time")?
                    .as_second();
                if at <= now {
                    return Err("expires_at is in the past");
                }
                Ok(at)
            })
            .transpose()?;
        Ok(NewRegistration {
            video_id: video_id.to_owned(),
            egress,
            label: self.label,
            expires_at,
        })
    }
}
