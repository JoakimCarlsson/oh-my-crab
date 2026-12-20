//! The sessions saved in crab's own folder, as `session/list` shows them: which are listed, in what pages, and how their times are written.

use std::cmp::Reverse;
use std::path::Path;

use omc_wire::SavedConversation;
use serde_json::{Value, json};

use super::rpc::RpcError;

/// How many sessions a page of `session/list` holds: enough that a picker fills its window with one request, and few enough that a page stays a small message however long the history is.
const PAGE: usize = 50;

/// Handles `session/list`: the saved sessions, newest first, in the page `params` ask for.
///
/// Only sessions whose folder crab recorded are listed, since ACP requires a `cwd` for each, and with a `cwd` in `params` only those opened in that folder.
///
/// # Errors
///
/// Fails with invalid parameters when `cwd` is not an absolute path or the cursor is not one this answered with, and otherwise when the saved sessions cannot be read.
pub(super) fn list(params: &Value) -> Result<Value, RpcError> {
    let cwd = match params.get("cwd").filter(|cwd| !cwd.is_null()) {
        Some(cwd) => {
            let cwd = cwd
                .as_str()
                .map(Path::new)
                .filter(|cwd| cwd.is_absolute())
                .ok_or_else(|| RpcError::invalid_params("cwd must be an absolute path"))?;
            Some(cwd)
        }
        None => None,
    };
    let cursor = match params.get("cursor").filter(|cursor| !cursor.is_null()) {
        Some(cursor) => Some(
            cursor
                .as_str()
                .ok_or_else(|| RpcError::invalid_params("cursor must be a string"))?,
        ),
        None => None,
    };
    let saved = omc_session::conversations(None, cwd).map_err(RpcError::internal)?;
    let (sessions, next) = page(saved, cursor, PAGE)?;
    let mut result = json!({ "sessions": sessions });
    if let Some(next) = next {
        result["nextCursor"] = json!(next);
    }
    Ok(result)
}

/// The page of `saved` that follows `cursor`, of at most `size` sessions, with the cursor of the page after it when there is one.
///
/// Sessions are ordered newest change first and by id among those that changed at the same moment, so that the cursor, which names the last session of the page by its place in that order, finds the same place again however the list has changed since. Sessions with no folder are left out.
///
/// # Errors
///
/// Fails with invalid parameters when `cursor` is not one this made.
fn page(
    mut saved: Vec<SavedConversation>,
    cursor: Option<&str>,
    size: usize,
) -> Result<(Vec<Value>, Option<String>), RpcError> {
    let after = cursor.map(place).transpose()?;
    saved.retain(|saved| saved.directory.is_some());
    saved.sort_by(|a, b| (Reverse(a.changed), &a.id).cmp(&(Reverse(b.changed), &b.id)));
    let mut rest: Vec<SavedConversation> = saved
        .into_iter()
        .filter(|saved| {
            after.as_ref().is_none_or(|(changed, id)| {
                (Reverse(saved.changed), &saved.id) > (Reverse(*changed), id)
            })
        })
        .collect();
    let more = rest.len() > size;
    rest.truncate(size);
    let next = rest
        .last()
        .filter(|_| more)
        .map(|last| format!("{}:{}", last.changed, last.id));
    Ok((rest.iter().filter_map(info).collect(), next))
}

/// The place in the order of sessions that a cursor names: the time of the last session of the page it follows, and its id.
///
/// # Errors
///
/// Fails with invalid parameters when `cursor` is not a time, a colon and an id.
fn place(cursor: &str) -> Result<(u64, String), RpcError> {
    cursor
        .split_once(':')
        .and_then(|(changed, id)| Some((changed.parse().ok()?, id.to_owned())))
        .filter(|(_, id): &(u64, String)| !id.is_empty())
        .ok_or_else(|| RpcError::invalid_params("the cursor is not one session/list gave"))
}

/// The `SessionInfo` of `saved`: its id, folder, title when it has one and the time it last changed; nothing for a session with no folder.
fn info(saved: &SavedConversation) -> Option<Value> {
    let mut info = json!({
        "sessionId": saved.id,
        "cwd": saved.directory.as_ref()?,
        "updatedAt": iso8601(saved.changed),
    });
    if let Some(title) = &saved.title {
        info["title"] = json!(title);
    }
    Some(info)
}

/// `milliseconds` since the Unix epoch as an ISO 8601 time in UTC, to the second.
fn iso8601(milliseconds: u64) -> String {
    let seconds = milliseconds / 1000;
    let (days, time) = (seconds / 86_400, seconds % 86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        time / 3600,
        time % 3600 / 60,
        time % 60
    )
}

/// The year, month and day of the day `days` days after 1 January 1970 in the proleptic Gregorian calendar.
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let shifted = days + 719_468;
    let era = shifted / 146_097;
    let day_of_era = shifted % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A saved session with the id, time and folder given.
    fn saved(id: &str, changed: u64, directory: Option<&str>) -> SavedConversation {
        SavedConversation {
            id: id.to_owned(),
            title: Some(format!("title of {id}")),
            directory: directory.map(PathBuf::from),
            changed,
            turns: 1,
            open: false,
        }
    }

    /// The ids of the sessions in `page`.
    fn ids(sessions: &[Value]) -> Vec<&str> {
        sessions
            .iter()
            .map(|session| session["sessionId"].as_str().unwrap())
            .collect()
    }

    /// Times are written as ISO 8601 in UTC, across leap days and years.
    #[test]
    fn times_are_iso_8601() {
        assert_eq!(iso8601(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso8601(1_761_747_735_000), "2025-10-29T14:22:15Z");
        assert_eq!(iso8601(951_825_600_999), "2000-02-29T12:00:00Z");
        assert_eq!(iso8601(4_102_444_799_000), "2099-12-31T23:59:59Z");
    }

    /// A session is told with its folder and time, and its title only when it has one; one with no folder is not told at all.
    #[test]
    fn a_session_is_told_by_its_folder_and_time() {
        let mut one = saved("a", 1_761_747_735_000, Some("/w"));
        assert_eq!(
            info(&one).unwrap(),
            json!({"sessionId":"a","cwd":"/w","title":"title of a","updatedAt":"2025-10-29T14:22:15Z"})
        );
        one.title = None;
        assert!(info(&one).unwrap().get("title").is_none());
        assert!(info(&saved("b", 0, None)).is_none());
    }

    /// Pages follow one another newest first, by id among sessions that changed together, until a page has no cursor; sessions with no folder are skipped.
    #[test]
    fn pages_follow_the_cursor_to_the_end() {
        let all = vec![
            saved("c", 100, Some("/w")),
            saved("a", 300, Some("/w")),
            saved("x", 999, None),
            saved("b", 300, Some("/w")),
            saved("d", 50, Some("/w")),
        ];
        let (first, next) = page(all.clone(), None, 2).unwrap();
        assert_eq!(ids(&first), ["a", "b"]);
        assert_eq!(next.as_deref(), Some("300:b"));
        let (second, next) = page(all.clone(), next.as_deref(), 2).unwrap();
        assert_eq!(ids(&second), ["c", "d"]);
        assert_eq!(next, None);
        let (whole, next) = page(all.clone(), None, 4).unwrap();
        assert_eq!((ids(&whole), next), (vec!["a", "b", "c", "d"], None));
        let (none, next) = page(Vec::new(), None, 2).unwrap();
        assert!((none.is_empty(), next.is_none()) == (true, true));
    }

    /// A cursor stays right when sessions come and go between requests, and a cursor that is not one of crab's is refused as bad parameters.
    #[test]
    fn cursors_are_stable_and_checked() {
        let (_, next) = page(
            vec![
                saved("a", 300, Some("/w")),
                saved("b", 200, Some("/w")),
                saved("c", 100, Some("/w")),
            ],
            None,
            1,
        )
        .unwrap();
        assert_eq!(next.as_deref(), Some("300:a"));
        let changed = vec![
            saved("n", 400, Some("/w")),
            saved("b", 200, Some("/w")),
            saved("c", 100, Some("/w")),
        ];
        let (second, _) = page(changed, next.as_deref(), 5).unwrap();
        assert_eq!(ids(&second), ["b", "c"]);
        for bad in ["", "x", "1:", ":a", "a:b", "-1:a"] {
            let error = page(Vec::new(), Some(bad), 1).unwrap_err();
            assert_eq!(error.code, super::super::rpc::INVALID_PARAMS, "{bad}");
        }
    }

    /// A folder that is not an absolute path, or a cursor that is not a string, is refused before anything is read.
    #[test]
    fn parameters_are_checked() {
        for params in [
            json!({"cwd":"relative"}),
            json!({"cwd":3}),
            json!({"cursor":3}),
        ] {
            assert_eq!(
                list(&params).unwrap_err().code,
                super::super::rpc::INVALID_PARAMS,
                "{params}"
            );
        }
    }
}
