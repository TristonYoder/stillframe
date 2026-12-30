//! What goes into an export: database rows as JSON, and where each file sits in the zip.
//! Only the columns listed here leave the server, so tokens and secrets never do.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};
use sqlx::SqliteConnection;

use crate::error::{ApiError, ApiResult};

pub struct Table {
    pub name: &'static str,
    /// Its file under `data/`.
    pub file: &'static str,
    pub columns: &'static [&'static str],
    /// Columns holding JSON, written as JSON.
    pub json: &'static [&'static str],
    /// Left out on purpose: tied to this server or secret.
    #[cfg_attr(not(test), allow(dead_code))]
    pub skipped: &'static [&'static str],
    pub filter: &'static str,
    /// Whether an import puts these rows back.
    pub imported: bool,
}

const fn table(name: &'static str, file: &'static str, columns: &'static [&'static str]) -> Table {
    Table {
        name,
        file,
        columns,
        json: &[],
        skipped: &[],
        filter: "1",
        imported: true,
    }
}

/// Files that are part of the organization: not deleted, or still named by a playlist or
/// soundtrack. The latter travel without their bytes.
pub const MEDIA_KEPT: &str = "((trash_id IS NULL
      AND (slide_render = 0
        OR EXISTS (SELECT 1 FROM playlist_source_media ps WHERE ps.media_id = media.id)))
    OR EXISTS (SELECT 1 FROM playlist_uses pm WHERE pm.media_id = media.id)
    OR EXISTS (SELECT 1 FROM soundtrack_media sm WHERE sm.media_id = media.id)
    OR EXISTS (SELECT 1 FROM template_media tm WHERE tm.media_id = media.id))";

/// The settings that belong to the organization; an import takes no others.
pub const SETTING_KEYS: &[&str] = &[
    "org_name",
    "org_timezone",
    "org_theme",
    "org_logo_light",
    "org_logo_dark",
    "org_icon_light",
    "org_icon_dark",
    "guest_remote_enabled",
    "guest_remote_duration_minutes",
    "screen_alerts",
    "org_brand",
];

const SETTINGS: &str = "key IN ('org_name', 'org_timezone', 'org_theme',
    'org_logo_light', 'org_logo_dark', 'org_icon_light', 'org_icon_dark', 'guest_remote_enabled', 'guest_remote_duration_minutes',
    'screen_alerts', 'org_brand')";

/// In the order an import inserts them.
pub const TABLES: &[Table] = &[
    Table {
        filter: SETTINGS,
        ..table("settings", "settings", &["key", "value"])
    },
    table(
        "quality_profiles",
        "quality-profiles",
        &[
            "id",
            "name",
            "max_long_edge",
            "video_bitrate_bps",
            "codec",
            "reencode_within_limits",
            "is_default",
            "keep_original",
            "created_at",
            "updated_at",
        ],
    ),
    table(
        "spaces",
        "spaces",
        &[
            "id",
            "name",
            "everyone",
            "quota_bytes",
            "position",
            "created_at",
            "logo_light_sha256",
            "logo_dark_sha256",
            "guest_remote_enabled",
            "guest_remote_duration_minutes",
            "theme",
            "quality_profile_id",
        ],
    ),
    Table {
        skipped: &["last_seen_at", "idp_groups", "idp_groups_at"],
        ..table(
            "users",
            "people",
            &["subject", "display_name", "email", "timezone"],
        )
    },
    table(
        "space_members",
        "space-members",
        &["space_id", "subject", "role", "created_at"],
    ),
    table(
        "space_invites",
        "space-invites",
        &[
            "id",
            "space_id",
            "email",
            "role",
            "created_by",
            "created_at",
        ],
    ),
    table(
        "media_folders",
        "media-folders",
        &[
            "id",
            "space_id",
            "parent_id",
            "name",
            "created_at",
            "position",
            "slide_renders",
        ],
    ),
    Table {
        skipped: &["trash_id", "trash_folder_id"],
        filter: MEDIA_KEPT,
        ..table(
            "media",
            "media",
            &[
                "id",
                "space_id",
                "folder_id",
                "name",
                "path",
                "object_key",
                "kind",
                "sha256",
                "mime",
                "width",
                "height",
                "duration_ms",
                "codec",
                "hdr",
                "frame_rate",
                "source_filename",
                "source_sha256",
                "thumbnail_sha256",
                "size",
                "missing_at",
                "created_by",
                "created_at",
                "source_fingerprint",
                "sha_verified",
                "slide_render",
                "render_unused_at",
            ],
        )
    },
    Table {
        json: &["defaults", "items", "sections", "soundtrack"],
        ..table(
            "playlists",
            "playlists",
            &[
                "id",
                "space_id",
                "folder_id",
                "name",
                "version",
                "loop",
                "defaults",
                "items",
                "updated_at",
                "updated_by",
                "soundtrack",
                "sections",
            ],
        )
    },
    table(
        "playlist_media",
        "playlist-media",
        &["playlist_id", "media_id"],
    ),
    table(
        "playlist_source_media",
        "playlist-source-media",
        &["playlist_id", "media_id"],
    ),
    Table {
        json: &["tracks"],
        ..table(
            "soundtracks",
            "soundtracks",
            &[
                "id",
                "space_id",
                "folder_id",
                "name",
                "version",
                "shuffle",
                "volume",
                "duck_volume",
                "fade_ms",
                "tracks",
                "updated_at",
                "updated_by",
            ],
        )
    },
    table(
        "soundtrack_media",
        "soundtrack-media",
        &["soundtrack_id", "media_id"],
    ),
    table(
        "playlist_soundtracks",
        "playlist-soundtracks",
        &["playlist_id", "soundtrack_id"],
    ),
    Table {
        json: &["source"],
        ..table(
            "templates",
            "templates",
            &[
                "id",
                "space_id",
                "name",
                "version",
                "source",
                "updated_at",
                "updated_by",
            ],
        )
    },
    table(
        "template_media",
        "template-media",
        &["template_id", "media_id"],
    ),
    table(
        "floor_plans",
        "floor-plans",
        &[
            "id",
            "name",
            "image_sha256",
            "image_width",
            "image_height",
            "position",
            "created_at",
        ],
    ),
    Table {
        // Players pair again, and what is playing by hand is of the moment.
        skipped: &[
            "last_seen_at",
            "last_heard_at",
            "node_id",
            "last_node_id",
            "created_by_node",
            "override_set",
            "override_playlist_id",
            "override_until",
            "override_set_at",
            "override_set_by",
            "override_set_by_name",
            "override_space_id",
            "override_group_id",
        ],
        ..table(
            "screens",
            "screens",
            &[
                "id",
                "name",
                "fallback_playlist_id",
                "timezone",
                "created_at",
                "placement_plan_id",
                "placement_x",
                "placement_y",
                "placement_width",
                "placement_style",
            ],
        )
    },
    table("screen_spaces", "screen-spaces", &["screen_id", "space_id"]),
    Table {
        json: &["fallback_skip_screen_ids"],
        ..table(
            "screen_groups",
            "screen-groups",
            &[
                "id",
                "name",
                "fallback_playlist_id",
                "fallback_skip_screen_ids",
                "fallback_set_at",
                "created_at",
            ],
        )
    },
    table(
        "screen_group_spaces",
        "screen-group-spaces",
        &["group_id", "space_id"],
    ),
    table(
        "screen_group_screens",
        "screen-group-screens",
        &["group_id", "screen_id"],
    ),
    Table {
        json: &[
            "screen_ids",
            "days",
            "skip_dates",
            "group_ids",
            "skip_screen_ids",
        ],
        ..table(
            "schedule_entries",
            "schedules",
            &[
                "id",
                "playlist_id",
                "title",
                "screen_ids",
                "kind",
                "enabled",
                "days",
                "start_time",
                "end_time",
                "starts_on",
                "ends_on",
                "skip_dates",
                "starts_at",
                "ends_at",
                "created_at",
                "updated_at",
                "group_ids",
                "skip_screen_ids",
                "created_by",
                "needs_resolution",
            ],
        )
    },
    // For reference only: players and their outputs are paired again.
    Table {
        json: &["outputs", "capabilities", "wanted_outputs"],
        skipped: &[
            "token_hash",
            "assignments_version",
            "applied_assignments_version",
            "last_seen_at",
            "last_ip",
            "created_by",
        ],
        imported: false,
        ..table(
            "nodes",
            "players",
            &[
                "id",
                "name",
                "model",
                "os_version",
                "app_version",
                "outputs",
                "single",
                "mode",
                "max_screens",
                "capabilities",
                "created_at",
                "wanted_outputs",
            ],
        )
    },
    Table {
        json: &["settings"],
        skipped: &["updated_by"],
        imported: false,
        ..table(
            "assignments",
            "player-outputs",
            &[
                "node_id",
                "output_key",
                "job",
                "screen_id",
                "settings",
                "updated_at",
            ],
        )
    },
];

pub const AUDIT: Table = Table {
    json: &["detail"],
    ..table(
        "audit_log",
        "audit-log",
        &[
            "id",
            "at",
            "actor",
            "actor_name",
            "action",
            "target",
            "detail",
            "org_level",
        ],
    )
};

/// Uploaded images the server keeps by hash: logos, floor plans, thumbnails.
pub const BLOBS: Table = table(
    "bucket_blobs",
    "blobs",
    &["sha256", "space_id", "size", "created_at"],
);

/// Rows read at a time, so a large table never sits in memory.
const PAGE: i64 = 500;

/// The next rows of `t` after row `after`, and the row to go on from. Empty at the end.
pub async fn page(
    conn: &mut SqliteConnection,
    t: &Table,
    after: i64,
) -> ApiResult<(Vec<Map<String, Value>>, i64)> {
    let pairs: Vec<String> = t
        .columns
        .iter()
        .map(|c| {
            if t.json.contains(c) {
                format!("'{c}', json(\"{c}\")")
            } else {
                format!("'{c}', \"{c}\"")
            }
        })
        .collect();
    let sql = format!(
        "SELECT rowid, json_object({}) FROM {} WHERE ({}) AND rowid > ? ORDER BY rowid LIMIT {PAGE}",
        pairs.join(", "),
        t.name,
        t.filter
    );
    let found: Vec<(i64, String)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(after)
        .fetch_all(conn)
        .await?;
    let last = found.last().map_or(after, |(id, _)| *id);
    let rows = found
        .iter()
        .map(|(_, r)| serde_json::from_str(r).map_err(ApiError::internal))
        .collect::<ApiResult<_>>()?;
    Ok((rows, last))
}

pub fn text<'a>(row: &'a Map<String, Value>, key: &str) -> &'a str {
    row.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// A name every computer accepts as one folder or file.
pub fn safe_name(name: &str, fallback: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '-',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let mut cleaned = cleaned.trim_matches([' ', '.']).to_string();
    while cleaned.len() > 120 {
        cleaned.pop();
    }
    let cleaned = cleaned.trim_end_matches([' ', '.']);
    let device = cleaned.split('.').next().unwrap_or_default().to_uppercase();
    let reserved = matches!(device.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (device.len() == 4
            && (device.starts_with("COM") || device.starts_with("LPT"))
            && device.ends_with(|c: char| c.is_ascii_digit()));
    match cleaned {
        "" => fallback.to_string(),
        c if reserved => format!("_{c}"),
        c => c.to_string(),
    }
}

fn extension(name: &str) -> Option<&str> {
    let (stem, ext) = name.rsplit_once('.')?;
    (!stem.is_empty()
        && (1..=5).contains(&ext.len())
        && ext.chars().all(|c| c.is_ascii_alphanumeric()))
    .then_some(ext)
}

fn mime_extension(mime: &str) -> Option<&'static str> {
    Some(match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/heic" => "heic",
        "image/svg+xml" => "svg",
        "video/mp4" => "mp4",
        "video/quicktime" => "mov",
        "video/webm" => "webm",
        "audio/mpeg" => "mp3",
        "audio/mp4" => "m4a",
        "audio/wav" => "wav",
        "audio/aiff" => "aiff",
        "image/tiff" => "tif",
        "image/heif" => "heif",
        "video/x-m4v" => "m4v",
        "audio/flac" => "flac",
        "application/pdf" => "pdf",
        _ => return None,
    })
}

/// Hands out paths under `media/`, never the same one twice on any file system.
pub struct Names {
    spaces: HashMap<String, String>,
    folders: HashMap<String, (String, Option<String>)>,
    used: HashSet<String>,
}

impl Names {
    pub fn new(spaces: &[Map<String, Value>], folders: &[Map<String, Value>]) -> Self {
        let mut taken = HashSet::new();
        let spaces = spaces
            .iter()
            .map(|s| {
                let name = unique(&mut taken, &safe_name(text(s, "name"), "Space"), "");
                (text(s, "id").to_string(), name)
            })
            .collect();
        let folders = folders
            .iter()
            .map(|f| {
                let parent = f.get("parent_id").and_then(Value::as_str).map(String::from);
                (
                    text(f, "id").to_string(),
                    (safe_name(text(f, "name"), "Folder"), parent),
                )
            })
            .collect();
        Names {
            spaces,
            folders,
            used: HashSet::new(),
        }
    }

    pub fn media(&mut self, row: &Map<String, Value>) -> String {
        // Slides' pictures are for the importing server, not files to browse.
        if row
            .get("slide_render")
            .and_then(Value::as_i64)
            .is_some_and(|v| v != 0)
        {
            let id = safe_name(text(row, "id"), "slide");
            let ext = mime_extension(text(row, "mime")).unwrap_or("bin");
            return unique(
                &mut self.used,
                &format!("data/slide-renders/{id}"),
                &format!(".{ext}"),
            );
        }
        let mut parts = vec![];
        let mut folder = row.get("folder_id").and_then(Value::as_str);
        while let Some((name, parent)) = folder.and_then(|id| self.folders.get(id)) {
            // A loop in the tree must not loop here.
            if parts.len() >= 24 {
                break;
            }
            parts.push(name.clone());
            folder = parent.as_deref();
        }
        parts.push(
            self.spaces
                .get(text(row, "space_id"))
                .cloned()
                .unwrap_or_else(|| "Other".into()),
        );
        parts.reverse();
        let mut name = safe_name(text(row, "name"), "File");
        let ext = extension(&name).map(String::from).or_else(|| {
            [text(row, "source_filename"), text(row, "object_key")]
                .into_iter()
                .find_map(extension)
                .map(String::from)
                .or_else(|| mime_extension(text(row, "mime")).map(String::from))
        });
        let ext = ext.map(|e| format!(".{e}")).unwrap_or_default();
        if let Some(stem) = name.strip_suffix(&ext) {
            name = stem.to_string();
        }
        let dir = format!("media/{}", parts.join("/"));
        let stem = format!("{dir}/{name}");
        unique(&mut self.used, &stem, &ext)
    }
}

fn unique(used: &mut HashSet<String>, stem: &str, ext: &str) -> String {
    let mut path = format!("{stem}{ext}");
    let mut n = 1;
    while !used.insert(path.to_lowercase()) {
        n += 1;
        path = format!("{stem} ({n}){ext}");
    }
    path
}

pub struct Readme<'a> {
    pub org: &'a str,
    pub made: &'a str,
    pub include_media: bool,
    pub include_audit_log: bool,
    pub missing: &'a [String],
}

pub fn readme(r: &Readme) -> String {
    let brand = crate::BRAND_NAME;
    let mut out = format!(
        "{org}: a copy of your organization\nMade {made} by {brand}.\n\n\
         WHAT IS HERE\n\n\
         data/      Spaces, playlists, soundtracks, templates, schedules, screens, settings and people, as JSON.\n",
        org = r.org,
        made = r.made,
    );
    if r.include_media {
        out.push_str(
            "media/     Your files in the formats they are stored in, by space and folder.\n",
        );
    }
    out.push_str(
        "blobs/     Logos, floor plans and preview images, named by their SHA-256.\n\
         export.json  What this copy is.\n\n\
         WHAT IS NOT HERE\n\n\
         - Items in Recently Deleted. To include something, put it back first, then make a new copy.\n  \
           A file that a playlist still uses is listed in data/media.json, without the file.\n\
         - Backups.\n\
         - Passwords, API keys, guest links and pairing codes. Screens and players pair again.\n\
         - What is playing right now, and each screen's activity.\n",
    );
    if !r.include_media {
        out.push_str("- Media files. You left them out of this copy.\n");
    }
    if !r.include_audit_log {
        out.push_str("- The audit log. You left it out of this copy.\n");
    }
    out.push_str(&format!(
        "\nIMPORT IT INTO ANOTHER ORGANIZATION\n\n\
         Keep this zip as it is. In {brand} Studio, or in the web console where there is one,\n\
         open Settings of a new, empty organization and choose Import a Copy. Then invite your\n\
         people from the list it shows. Screens keep their names and schedules; move their\n\
         players from the server they came from, or connect them again. API keys and the audit\n\
         log stay behind.\n\
         \nLOAD IT INTO YOUR OWN SERVER\n\n\
         1. Set up a new {brand} server with its file storage. Do not add anything to it.\n\
         2. Stop the server.\n\
         3. Unzip this file.\n\
         4. Run, with the server's usual settings:\n\n       \
         {slug}-server import /path/to/the/unzipped/folder\n\n\
         5. Start the server, then pair your screens.\n\n\
         People get their spaces back when they sign in with the same email address.\n\
         Organization admins come from your sign-in provider's admin group.\n",
        slug = crate::BRAND_SLUG,
    ));
    if !r.missing.is_empty() {
        out.push_str("\nFILES THAT COULD NOT BE READ\n\nStorage no longer had these:\n\n");
        for path in r.missing {
            out.push_str(&format!("- {path}\n"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A new column must be exported, or listed as left out.
    #[tokio::test]
    async fn every_column_is_exported_or_left_out_on_purpose() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::config::Config::defaults(dir.path().to_path_buf());
        let s = crate::build_state(cfg).await.unwrap();
        for t in TABLES.iter().chain([&AUDIT, &BLOBS]) {
            let actual: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info(?)")
                .bind(t.name)
                .fetch_all(&s.db)
                .await
                .unwrap();
            let listed: HashSet<&str> = t.columns.iter().chain(t.skipped).copied().collect();
            for column in &actual {
                // Blob rows name who sent them and whether they are still coming.
                let blob =
                    t.name == "bucket_blobs" && ["created_by", "pending"].contains(&&**column);
                assert!(blob || listed.contains(&**column), "{}.{column}", t.name);
            }
            for column in &listed {
                assert!(
                    actual.iter().any(|a| a == column),
                    "{}.{column} is gone",
                    t.name
                );
            }
        }
    }

    #[test]
    fn the_settings_filter_names_every_key() {
        assert_eq!(SETTINGS.matches('\'').count(), SETTING_KEYS.len() * 2);
        assert!(SETTING_KEYS
            .iter()
            .all(|k| SETTINGS.contains(&format!("'{k}'"))));
    }

    #[test]
    fn names_are_safe_and_never_repeat() {
        assert_eq!(safe_name("a/b:c?", "x"), "a-b-c-");
        assert_eq!(safe_name("..", "x"), "x");
        assert_eq!(safe_name("con.png", "x"), "_con.png");
        assert!(safe_name(&"é".repeat(200), "x").len() <= 120);

        let row = |v: Value| v.as_object().unwrap().clone();
        let spaces = [row(json!({ "id": "s", "name": "Lobby" }))];
        let folders = [row(
            json!({ "id": "f", "name": "Art/2026", "parent_id": null }),
        )];
        let mut names = Names::new(&spaces, &folders);
        let file = row(json!({
            "space_id": "s", "folder_id": "f", "name": "Poster",
            "object_key": "spaces/s/1/poster.png",
        }));
        assert_eq!(names.media(&file), "media/Lobby/Art-2026/Poster.png");
        assert_eq!(names.media(&file), "media/Lobby/Art-2026/Poster (2).png");
        let other = row(json!({ "space_id": "s", "name": "POSTER.png" }));
        assert_eq!(names.media(&other), "media/Lobby/POSTER.png");
    }
}
