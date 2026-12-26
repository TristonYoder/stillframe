# Canvas model

A slide is one composed picture, with an optional video under it. Motion happens only between
items (`transition`: cut, dissolve, push). Studio renders the pictures; players never read a
slide's design.

## Playlist

`sections[]`: `{ id, name, backdrop? }`. Items join a section with `section_id`. At most 200.
`backdrop`: `{ media_id (video), audio: mute|play|duck_bed|pause_bed, shade:
none|left|right|top|bottom|full, fit: fill|fit }`. `shade` is a darkening gradient the player
draws from that edge, between the video and the overlay.

## Item fields

| Field | Meaning |
| --- | --- |
| `section_id` | A section of this playlist |
| `trim_in_ms`, `trim_out_ms` | Video items, and slides with `video`. Start before end, within the video |
| `poster_ms` | Poster frame time, within the video |
| `notes` | Up to 4000 characters. Editors and operators only |
| `show_from`, `show_until` | Show dates |
| `slide` | Image items only |

`slide`: `{ overlay?: { "2160"?, "1080"? }, video?, theme_rev?, renderer_version?, source? }`.
The item's `media_id` is the flat picture: what older players show, and what any player shows
when it can't play the video.

- `overlay` files are PNGs with alpha (checked from the file's header). Upload them as PNG,
  not converted. A file used as an overlay can only be replaced by another such PNG.
- `video` is the slide's own video. Leave it out inside a section with a backdrop.
- `source` is the editor's: an object of up to 256 KB, with `layers[]` objects that each have a
  `type`. The server keeps it as sent. Strings in it may be 20,000
  characters. Any string that is a file id counts as a use of that file, and is remapped when the
  playlist is copied to another space. A file only `source` names is kept, but isn't in the
  playlist's size or sent to players.

A playlist's items and sections are at most 12 MB together.

## Templates and brand

`GET|POST /v1/templates`, `GET|PUT|DELETE /v1/templates/{id}`:
`{ id, space_id, name, version, source }`. Viewers read, editors write, `source` up to 1 MB.
File ids in `source` count as uses. Lists leave `source` out. Delete is permanent.

`GET|PUT /v1/brand`: `{ version, colors: { name: "#RRGGBB" }, fonts: [{ role, family }],
logos: [{ name, sha256 }] }`. People and keys read, organization admins write. A part left out
keeps what is stored. A PUT with a `version` that isn't the stored one gets 409; removing a logo
needs the `version`.

`POST /v1/brand/logos`: the image as the request body, `Content-Type` `image/png` or
`image/jpeg`, up to 1 MB, organization admins. The server stores it and returns `{ sha256 }`.

## Keeping the fields

- In `PUT /v1/playlists/{id}`, a canvas field that is left out keeps the stored value, and
  `null` clears it. `sections` left out keeps them.
- Items are matched by `id`, so send it back. An item sent without one is taken to be the stored
  item at the same position only if `kind`, `media_id` and `pages` match; otherwise it is new and
  has none of the old item's fields.
- A client that rebuilds items from the fields it knows, such as a duplicate under a new id, gets
  no `slide` or trim on the copy.
- `slide`, `trim_in_ms`, `trim_out_ms` and `poster_ms` belong to the picture: left out, they are
  kept only while the item's `kind` and `media_id` stay the same. A client that changes
  `media_id` and sends the old `slide` keeps it, so editors clear both together.
- Copies, Recently Deleted and organization export carry everything.
- Trim is checked when it changes. A file replaced by a shorter video can leave a trim past its
  end, so players clamp.

## Device manifest

`canvas_version: 1` at the top level. In `playlists[]` (and `playlist`):

- `sections[]` with `backdrop`, only sections an item is in.
- items: `section_id`, `trim_in_ms`, `trim_out_ms`, `poster_ms`, `slide.overlay`,
  `slide.video`, `transition`. Never `notes`, `source`, `theme_rev` or `renderer_version`.

`media` and `assets` include overlays, slide videos and backdrops, so players cache them with
everything else. A missing file is left out: a slide with no overlay left, or without its video,
loses `slide`; a section loses `backdrop`.

How a player reads an image item:

1. `slide.video`: play it, with the overlay for the output's height on top if there is one.
2. Otherwise `slide.overlay` in a section with a `backdrop`: show the overlay over the backdrop,
   which keeps playing across such items.
3. Otherwise show `media_id` full frame. It covers any backdrop.

Use the other overlay size, scaled, when yours isn't listed. A slide over a backdrop always has
an overlay, even an empty one.
