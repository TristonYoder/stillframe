//! Show dates on playlist items.

mod common;
use common::*;

async fn update(app: &App, id: &str, items: Value) -> Resp {
    let current = app.get(&format!("/v1/playlists/{id}")).await;
    app.call(
        "PUT",
        &format!("/v1/playlists/{id}"),
        Some(json!({
            "base_version": current["version"],
            "name": current["name"],
            "loop": current["loop"],
            "defaults": current["defaults"],
            "items": items,
        })),
    )
    .await
}

#[tokio::test]
async fn an_update_without_show_dates_keeps_them_and_null_clears_them() {
    let app = App::new().await;
    let g = app.space().await;
    let (media, _) = app.media(&g, "image", "image/png", b"open house").await;
    let id = app
        .playlist(
            &app.token,
            &g,
            "P",
            json!([{
                "kind": "image", "media_id": media,
                "show_from": "2027-03-01T00:00", "show_until": "2027-03-14T23:59",
            }]),
        )
        .await;
    let made = app.get(&format!("/v1/playlists/{id}")).await;
    assert_eq!(made["timezone"].as_str(), Some(app.state.org_tz().name()));
    let item = made["items"][0]["id"].clone();

    // An older app sends the item back without the keys.
    let old = json!([{ "id": item, "kind": "image", "media_id": media, "label": "Renamed" }]);
    let kept = update(&app, &id, old).await.ok().json();
    assert_eq!(kept["items"][0]["label"], "Renamed");
    assert_eq!(kept["items"][0]["show_from"], "2027-03-01T00:00");
    assert_eq!(kept["items"][0]["show_until"], "2027-03-14T23:59");

    // One key named, the other left alone.
    let one = json!([{ "id": item, "kind": "image", "media_id": media, "show_from": null }]);
    let cleared = update(&app, &id, one).await.ok().json();
    assert!(cleared["items"][0].get("show_from").is_none());
    assert_eq!(cleared["items"][0]["show_until"], "2027-03-14T23:59");

    let both = json!([{
        "id": item, "kind": "image", "media_id": media, "show_from": null, "show_until": null,
    }]);
    let cleared = update(&app, &id, both).await.ok().json();
    assert!(cleared["items"][0].get("show_until").is_none());

    // A copy carries them.
    let dated = json!([{
        "id": item, "kind": "image", "media_id": media, "show_until": "2027-03-14T23:59",
    }]);
    update(&app, &id, dated).await.ok();
    let copy = app
        .call(
            "POST",
            &format!("/v1/playlists/{id}/copy"),
            Some(json!({ "space_id": g })),
        )
        .await
        .created()
        .json();
    assert_eq!(copy["items"][0]["show_until"], "2027-03-14T23:59");
}

#[tokio::test]
async fn show_dates_must_be_well_formed_and_in_order() {
    let app = App::new().await;
    let g = app.space().await;
    let (media, _) = app.media(&g, "image", "image/png", b"camp").await;
    let id = app
        .playlist(
            &app.token,
            &g,
            "P",
            json!([{ "kind": "image", "media_id": media, "show_from": "2027-04-01T09:00" }]),
        )
        .await;
    let item = app.get(&format!("/v1/playlists/{id}")).await["items"][0]["id"].clone();
    for (from, until) in [
        (json!("2027-04-01"), json!(null)),
        (json!("2027-04-01T09:00Z"), json!(null)),
        (json!("2027-04-02T09:00"), json!("2027-04-02T09:00")),
    ] {
        let items = json!([{
            "id": item, "kind": "image", "media_id": media,
            "show_from": from, "show_until": until,
        }]);
        let r = update(&app, &id, items).await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(r.json()["reason"], "item_show_dates");
    }
    // An end before the stored start is refused too.
    let items = json!([{
        "id": item, "kind": "image", "media_id": media, "show_until": "2027-03-01T00:00",
    }]);
    let r = update(&app, &id, items).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn a_screen_preview_marks_and_leaves_out_items_outside_their_dates() {
    let app = App::new().await;
    let g = app.space().await;
    let (media, _) = app.media(&g, "image", "image/png", b"coat drive").await;
    let id = app
        .playlist(
            &app.token,
            &g,
            "P",
            json!([
                { "kind": "image", "media_id": media, "show_until": "2000-01-01T00:00" },
                { "kind": "image", "media_id": media, "show_from": "2000-01-01T00:00" },
            ]),
        )
        .await;
    let (_, token) = pair(&app, &g, "Lobby", Some(&id)).await;
    let preview = app
        .get_as(&token, &format!("/v1/device/playlists/{id}/preview"))
        .await;
    assert_eq!(preview["item_count"], 1);
    assert_eq!(preview["items"][0]["off_air"], true);
    assert_eq!(preview["items"][1]["off_air"], false);
    // The manifest keeps both, so a screen that is offline can still use them later.
    let manifest = app.get_as(&token, "/v1/device/manifest").await;
    assert_eq!(
        manifest["playlists"][0]["items"].as_array().unwrap().len(),
        2
    );
    assert!(manifest["playlists"][0]["timezone"].is_string());
}
