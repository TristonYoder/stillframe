//! The organization's square icon: branding kept beside its logo, never a library file.

mod common;
use common::*;

use screen_server::export;

#[tokio::test]
async fn an_icon_is_kept_like_the_logo_and_stays_out_of_the_library() {
    let app = App::with(|c| c.export_min_part = 1024).await;
    let logo = app.upload_bucket(b"wide logo").await;
    let icon = app.upload_bucket(b"square icon").await;
    let set = app
        .call(
            "PATCH",
            "/v1/settings",
            Some(json!({ "logo_light_sha256": logo, "icon_light_sha256": icon })),
        )
        .await
        .ok()
        .json();
    assert_eq!(set["icon_light_sha256"], icon);
    assert!(set.get("icon_dark_sha256").is_none());
    let listed = app.get("/v1/me/organizations").await;
    assert_eq!(listed["organizations"][0]["icon_light_sha256"], icon);
    assert_eq!(app.get("/v1/media").await, json!([]));
    // The console reads the picture from the server itself.
    let served = app
        .call("GET", &format!("/v1/brand/logos/{icon}"), None)
        .await
        .ok();
    assert_eq!(&served.body[..], b"square icon");
    let other = app.upload_bucket(b"not a logo").await;
    let refused = app
        .call("GET", &format!("/v1/brand/logos/{other}"), None)
        .await;
    assert_eq!(refused.status, 404);
    let made = app
        .call("POST", "/v1/exports", Some(json!({})))
        .await
        .created()
        .id();
    while export::run_once(&app.state).await {}
    let mut zip = open_zip(&app.get(&format!("/v1/exports/{made}/download")).await).await;
    let dir = tempfile::tempdir().unwrap();
    unzip(&mut zip, dir.path());
    let new = App::new().await;
    export::import(&new.state, dir.path()).await.unwrap();
    // The import is run before the server starts, so read what it wrote.
    let kept: String =
        sqlx::query_scalar("SELECT value FROM settings WHERE key = 'org_icon_light'")
            .fetch_one(&new.state.db)
            .await
            .unwrap();
    assert_eq!(kept, icon);
    assert_eq!(new.blob(&icon).await.unwrap(), b"square icon");

    let cleared = app
        .call(
            "PATCH",
            "/v1/settings",
            Some(json!({ "icon_light_sha256": "" })),
        )
        .await
        .ok()
        .json();
    assert!(cleared.get("icon_light_sha256").is_none());
    assert_eq!(cleared["logo_light_sha256"], logo);
    assert!(app.blob(&icon).await.is_none());
    assert!(app.blob(&logo).await.is_some());
}
