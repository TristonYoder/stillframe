//! Overlaps between schedule entries, and the notices they raise.

use super::*;

#[derive(Serialize, Clone, Debug, PartialEq, Eq, Hash)]
pub struct Clash {
    /// Older entry first.
    pub entry_ids: [String; 2],
    pub screen_id: String,
    pub starts_at: DateTime<Utc>,
    pub ends_at: DateTime<Utc>,
}

pub(super) fn once_span(e: &Entry, tz: &Tz) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    let (Some(a), Some(b)) = (
        e.starts_at.as_deref().and_then(parse_local),
        e.ends_at.as_deref().and_then(parse_local),
    ) else {
        return None;
    };
    Some((local_to_utc(tz, a), local_to_utc(tz, b)))
}

/// Work one clash check may do, counted in pair comparisons. It grows with the square of the
/// entries and with their skipped dates, so it has to stop somewhere.
pub const CLASH_BUDGET: u64 = 20_000_000;
/// What looking around one date of a pair costs.
const ANCHOR_COST: u64 = 20;
/// Pair results remembered for the other screens that hold the same pair.
const MAX_KNOWN: usize = 200_000;

/// An entry's skipped dates, parsed and sorted.
fn skips_of(e: &Entry) -> Vec<NaiveDate> {
    let mut skips: Vec<NaiveDate> = e.skip_dates.iter().filter_map(|d| parse_date(d)).collect();
    skips.sort();
    skips
}

/// First overlap in `tz`; same layer/kind; weekly compared arbitrarily far; `now`.
pub fn overlap(
    a: &Entry,
    b: &Entry,
    tz: &Tz,
    now: DateTime<Utc>,
) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    let mut unlimited = u64::MAX;
    overlap_within(
        (a, &skips_of(a)),
        (b, &skips_of(b)),
        tz,
        now,
        &mut unlimited,
    )
}

/// `overlap` with the skipped dates already parsed. Gives up, leaving `budget` at zero.
fn overlap_within(
    (a, a_skips): (&Entry, &[NaiveDate]),
    (b, b_skips): (&Entry, &[NaiveDate]),
    tz: &Tz,
    now: DateTime<Utc>,
    budget: &mut u64,
) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    if !a.enabled || !b.enabled || a.kind != b.kind {
        return None;
    }
    let meet = |x: &[(DateTime<Utc>, DateTime<Utc>)], y: &[(DateTime<Utc>, DateTime<Utc>)]| {
        x.iter()
            .flat_map(|a| y.iter().map(move |b| (a.0.max(b.0), a.1.min(b.1))))
            .filter(|(start, end)| start < end && *end > now)
            .min()
    };
    if a.kind == EntryKind::Once {
        let x = once_span(a, tz)?;
        let y = once_span(b, tz)?;
        return meet(&[x], &[y]);
    }
    // Only the same weekday or a neighbouring one (past midnight) can meet.
    let near = |d: &u8| {
        b.days
            .iter()
            .any(|e| e == d || *e == d % 7 + 1 || *d == e % 7 + 1)
    };
    if !a.days.iter().any(near) {
        return None;
    }
    let date = |d: &Option<String>| d.as_deref().and_then(parse_date);
    let first = [date(&a.starts_on), date(&b.starts_on)]
        .into_iter()
        .flatten()
        .fold(now.with_timezone(tz).date_naive(), NaiveDate::max);
    let mut anchors: Vec<NaiveDate> = a_skips
        .iter()
        .chain(b_skips)
        .copied()
        .filter(|d| *d >= first)
        .collect();
    anchors.push(first);
    anchors.sort();
    anchors.dedup();
    // Scan two days before to ten after each anchor; occurrences spill.
    let mut done: Option<NaiveDate> = None;
    let days = |d: NaiveDate, n: i64| d.checked_add_signed(Duration::days(n));
    for anchor in anchors {
        // Dates are parsed within `YEARS`, so these never overflow; skip an anchor rather than panic.
        let (Some(skip_to), Some(start), Some(end), Some(next)) = (
            days(anchor, 8),
            days(anchor, -2),
            days(anchor, 10),
            days(anchor, 9),
        ) else {
            continue;
        };
        if done.is_some_and(|d| skip_to <= d) {
            continue;
        }
        if *budget < ANCHOR_COST {
            *budget = 0;
            return None;
        }
        *budget -= ANCHOR_COST;
        let from = local_to_utc(tz, start.and_time(NaiveTime::MIN));
        let to = local_to_utc(tz, end.and_time(NaiveTime::MIN));
        if let Some(found) = meet(
            &occurrences_skipping(a, a_skips, tz, from, to),
            &occurrences_skipping(b, b_skips, tz, from, to),
        ) {
            return Some(found);
        }
        done = Some(next);
    }
    None
}

/// Same-screen clashes in one layer; `only` filters. False when the work ran past `budget`, so
/// there may be clashes that aren't listed.
pub fn find_clashes(
    w: &World,
    screens: &[ScreenRow],
    entries: &[Entry],
    org: &Tz,
    now: DateTime<Utc>,
    only: Option<&str>,
    mut budget: u64,
) -> (Vec<Clash>, bool) {
    let mut sorted: Vec<&Entry> = entries.iter().filter(|e| e.enabled).collect();
    sorted.sort_by(|x, y| x.created_at.cmp(&y.created_at).then(x.id.cmp(&y.id)));
    let skips: Vec<Vec<NaiveDate>> = sorted.iter().map(|e| skips_of(e)).collect();
    let mut known: HashMap<(usize, usize, Tz), Option<Span>> = HashMap::new();
    let mut out = vec![];
    for row in screens {
        let Some(left) = budget.checked_sub(sorted.len() as u64) else {
            return (out, false);
        };
        budget = left;
        let tz = screen_tz(row, org);
        let here: Vec<usize> = (0..sorted.len())
            .filter(|i| w.applies(sorted[*i], &row.id).is_some())
            .collect();
        for (n, &i) in here.iter().enumerate() {
            for &j in &here[n + 1..] {
                let Some(left) = budget.checked_sub(1) else {
                    return (out, false);
                };
                budget = left;
                let (a, b) = (sorted[i], sorted[j]);
                if only.is_some_and(|id| a.id != id && b.id != id) {
                    continue;
                }
                let found = match known.get(&(i, j, tz)) {
                    Some(found) => *found,
                    None => {
                        let before = budget;
                        let found =
                            overlap_within((a, &skips[i]), (b, &skips[j]), &tz, now, &mut budget);
                        if found.is_none() && budget == 0 {
                            return (out, false);
                        }
                        if before != budget && known.len() < MAX_KNOWN {
                            known.insert((i, j, tz), found);
                        }
                        found
                    }
                };
                if let Some((starts_at, ends_at)) = found {
                    out.push(Clash {
                        entry_ids: [a.id.clone(), b.id.clone()],
                        screen_id: row.id.clone(),
                        starts_at,
                        ends_at,
                    });
                }
            }
        }
    }
    (out, true)
}

/// Something in the way of a save: an older entry, or another group's background.
#[derive(Serialize, Clone, Debug)]
pub struct Conflict {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playlist_name: Option<String>,
    /// `once`, `weekly` or `background`.
    pub kind: &'static str,
    /// The screens both want.
    pub screen_ids: Vec<String>,
    /// The first time they meet.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub starts_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ends_at: Option<DateTime<Utc>>,
}

/// What `cand` would meet on the screens it plays on, one item per older entry.
pub fn entry_conflicts(
    w: &World,
    screens: &[ScreenRow],
    entries: &[Entry],
    cand: &Entry,
    names: &HashMap<String, String>,
    org: &Tz,
    now: DateTime<Utc>,
) -> Vec<Conflict> {
    if !cand.enabled {
        return vec![];
    }
    let mine: Vec<&ScreenRow> = screens
        .iter()
        .filter(|row| w.applies(cand, &row.id).is_some())
        .collect();
    let mut out = vec![];
    for other in entries
        .iter()
        .filter(|e| e.id != cand.id && e.enabled && e.kind == cand.kind)
    {
        let mut known: HashMap<Tz, Option<Span>> = HashMap::new();
        let mut met = vec![];
        let mut first: Option<Span> = None;
        for row in mine.iter().filter(|r| w.applies(other, &r.id).is_some()) {
            let tz = screen_tz(row, org);
            if let Some(at) = *known
                .entry(tz)
                .or_insert_with(|| overlap(cand, other, &tz, now))
            {
                met.push(row.id.clone());
                first = Some(first.map_or(at, |f| f.min(at)));
            }
        }
        if let Some((starts_at, ends_at)) = first {
            met.sort();
            out.push(Conflict {
                entry_id: Some(other.id.clone()),
                group_id: None,
                title: other.title.clone(),
                playlist_name: other
                    .playlist_id
                    .as_ref()
                    .and_then(|p| names.get(p).cloned()),
                kind: match other.kind {
                    EntryKind::Once => "once",
                    EntryKind::Weekly => "weekly",
                },
                screen_ids: met,
                starts_at: Some(starts_at),
                ends_at: Some(ends_at),
            });
        }
    }
    out
}

/// Other groups' backgrounds on the members `group` would give its background to.
pub fn background_conflicts(
    w: &World,
    group: &str,
    names: &HashMap<String, String>,
) -> Vec<Conflict> {
    let mut others: Vec<&String> = w.groups.keys().filter(|g| *g != group).collect();
    others.sort();
    others
        .into_iter()
        .filter_map(|other| {
            let g = &w.groups[other];
            let mut screens: Vec<String> = g
                .screens
                .iter()
                .filter(|s| w.background_applies(group, s) && w.background_applies(other, s))
                .cloned()
                .collect();
            screens.sort();
            (!screens.is_empty()).then(|| Conflict {
                entry_id: None,
                group_id: Some(other.clone()),
                title: Some(g.name.clone()),
                playlist_name: g.fallback.as_ref().and_then(|p| names.get(p).cloned()),
                kind: "background",
                screen_ids: screens,
                starts_at: None,
                ends_at: None,
            })
        })
        .collect()
}

/// Clears the names of entries, groups and playlists the caller can't see.
pub fn redact_conflicts(p: &Principal, w: &World, entries: &[Entry], conflicts: &mut [Conflict]) {
    for c in conflicts {
        let entry = entries.iter().find(|e| Some(&e.id) == c.entry_id.as_ref());
        let group = c.group_id.as_ref().and_then(|g| w.groups.get(g));
        let visible = match (entry, &c.group_id) {
            (Some(e), _) => crate::access::can_see_entry(p, w, &e.screen_ids, &e.group_ids),
            (None, Some(g)) => crate::access::can_see_entry(p, w, &[], std::slice::from_ref(g)),
            (None, None) => false,
        };
        if !visible {
            c.title = None;
        }
        let playlist = entry
            .and_then(|e| e.playlist_id.as_ref())
            .or_else(|| group.and_then(|g| g.fallback.as_ref()));
        if !playlist.is_some_and(|id| crate::access::can_see_playlist(p, w, id)) {
            c.playlist_name = None;
        }
    }
}

/// How a save deals with what is in the way.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Resolution {
    /// Take those screens away from the older item.
    Replace,
    /// Leave those screens out of this one.
    Skip,
}

pub async fn playlist_names(s: &AppState) -> ApiResult<HashMap<String, String>> {
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT id, name FROM playlists")
        .fetch_all(&s.db)
        .await?;
    Ok(rows.into_iter().collect())
}

pub fn conflict_error(conflicts: &[Conflict]) -> ApiError {
    let mut e = ApiError::conflict(
        "schedule_conflict",
        "Another entry uses some of those screens then. Choose how to handle the overlap.",
    );
    e.details.conflicts = Some(json!(conflicts));
    e
}

/// Notify org admins when multiple groups provide background; newest wins.
async fn sync_background_notices(s: &AppState, w: &World, screens: &[ScreenRow]) -> ApiResult<()> {
    let open: Vec<String> = sqlx::query_scalar(
        "SELECT screen_id FROM notices WHERE kind = 'background_conflict' AND resolved_at IS NULL",
    )
    .fetch_all(&s.db)
    .await?;
    let mut open: HashSet<String> = open.into_iter().collect();
    for row in screens {
        let groups = w.background_groups(&row.id);
        if groups.len() < 2 {
            continue;
        }
        if !open.remove(&row.id) {
            crate::notices::create(
                s,
                None,
                "background_conflict",
                Some(&row.id),
                None,
                json!({ "screen_name": row.name, "group_ids": groups }),
            )
            .await?;
        }
    }
    for screen in open {
        sqlx::query("UPDATE notices SET resolved_at = ? WHERE kind = 'background_conflict' AND screen_id = ? AND resolved_at IS NULL")
            .bind(crate::util::now())
            .bind(screen)
            .execute(&s.db)
            .await?;
    }
    Ok(())
}

/// Recalculates schedule clashes and updates notices.
/// Returns clashes that were newly flagged.
pub async fn refresh_clashes(s: &AppState, actor: Option<&Principal>) -> ApiResult<Vec<Clash>> {
    // One at a time: saves queue here rather than each taking a core.
    let gate = s.clash_gate.clone().lock_owned().await;
    let w = World::load(s).await?;
    let screens = all_screens(s).await?;
    let entries = all_entries(s).await?;
    sync_background_notices(s, &w, &screens).await?;
    let org = s.org_tz();
    // The gate goes with the work, which carries on if the request is dropped.
    let (_gate, entries, (clashes, complete)) = tokio::task::spawn_blocking(move || {
        let found = find_clashes(&w, &screens, &entries, &org, Utc::now(), None, CLASH_BUDGET);
        (gate, entries, found)
    })
    .await
    .map_err(ApiError::internal)?;
    if !complete {
        tracing::warn!("the schedule is too large to check in full; keeping earlier clash flags");
    }
    let flagged: HashSet<&str> = clashes
        .iter()
        .flat_map(|c| c.entry_ids.iter().map(String::as_str))
        .collect();
    let mut newly: HashSet<String> = HashSet::new();
    for e in &entries {
        let now_flagged = flagged.contains(e.id.as_str());
        // A check cut short can't show an entry is clear.
        if now_flagged == e.needs_resolution || (!complete && !now_flagged && e.enabled) {
            continue;
        }
        sqlx::query("UPDATE schedule_entries SET needs_resolution = ? WHERE id = ?")
            .bind(now_flagged)
            .bind(&e.id)
            .execute(&s.db)
            .await?;
        if now_flagged {
            newly.insert(e.id.clone());
        } else {
            crate::notices::resolve_entry(s, &e.id).await?;
        }
    }
    let caused: Vec<Clash> = clashes
        .into_iter()
        .filter(|c| c.entry_ids.iter().any(|id| newly.contains(id)))
        .collect();
    for id in &newly {
        let Some(e) = entries.iter().find(|e| &e.id == id) else {
            continue;
        };
        let mine: Vec<&Clash> = caused.iter().filter(|c| c.entry_ids.contains(id)).collect();
        let detail = json!({ "clashes": mine, "title": e.title });
        let mut to: Vec<String> = e.created_by.iter().cloned().collect();
        if let Some(a) = actor.filter(|a| !a.is_device()) {
            if !to.contains(&a.subject) {
                to.push(a.subject.clone());
            }
        }
        for sub in to {
            crate::notices::create(
                s,
                Some(&sub),
                "schedule_conflict",
                None,
                Some(id),
                detail.clone(),
            )
            .await?;
        }
    }
    if !newly.is_empty() {
        notify_all(s).await;
    }
    Ok(caused)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clash_check_stops_at_its_budget() {
        let weekly = |skips: Vec<String>| -> Entry {
            Entry {
                id: "e".into(),
                playlist_id: None,
                playlist_name: None,
                title: None,
                screen_ids: vec![],
                group_ids: vec![],
                skip_screen_ids: vec![],
                kind: EntryKind::Weekly,
                enabled: true,
                days: vec![1],
                start_time: Some("09:00".into()),
                end_time: Some("10:00".into()),
                starts_on: None,
                ends_on: None,
                skip_dates: skips,
                starts_at: None,
                ends_at: None,
                created_by: None,
                needs_resolution: false,
                created_at: String::new(),
                updated_at: String::new(),
                access: None,
            }
        };
        // Alternate Mondays each, so they only meet once both lists run out.
        let monday = NaiveDate::from_ymd_opt(2030, 1, 7).unwrap();
        let every_other = |from: i64| -> Vec<String> {
            (0..200)
                .map(|n| (monday + Duration::weeks(from + 2 * n)).to_string())
                .collect()
        };
        let (a, b) = (weekly(every_other(0)), weekly(every_other(1)));
        let now = local_to_utc(&Tz::UTC, monday.and_time(NaiveTime::MIN));
        let run = |budget: &mut u64| {
            overlap_within(
                (&a, &skips_of(&a)),
                (&b, &skips_of(&b)),
                &Tz::UTC,
                now,
                budget,
            )
        };
        let mut little = 10 * ANCHOR_COST;
        assert_eq!(run(&mut little), None);
        assert_eq!(little, 0, "gave up rather than finding nothing");
        assert!(run(&mut { CLASH_BUDGET }).is_some());
    }
}
