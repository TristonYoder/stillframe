# DECISIONS

- `public_claim_url` is `{public_url}/claim` on `/v1/info` (present only when a public URL is configured). Per-code claim URLs remain on pairing start (`claim_url`).
- `Job.mirror` added with `mirror_of` in the assignment model/API. Mirrors are stored in the existing `assignments.screen_id` column (no new column) and `mirror_of` is reconstructed on read; mirror does not claim screen ownership.
- Studio output flow added as `GET /v1/nodes/{nodeId}/outputs?unassigned=true` and `POST /v1/nodes/{nodeId}/outputs/{outputKey}/assign` (`new_screen|mirror|confidence|off`). `new_screen` creates the screen under the device's existing authorisation (no extra code) and defaults to the node's paired spaces.
- Guest remote links use `sgr_` tokens (hashed at rest in `guest_links`, screen-scoped, expiring). Create: device token. List/revoke: Studio screen editor. Extend/stop-sharing: guest token. Guest principals are denied by default except screen-scoped remote/device endpoints and guest self endpoints.
- Org guest-remote defaults live in settings (`guest_remote_enabled` default false, `guest_remote_duration_minutes` default 2880). Per-space override columns exist and are honored by the effective-setting resolver; space PATCH/GET API fields were not added.
- Guest websocket: guest tokens are refused on `/v1/ws` (403, reason `guest_not_allowed`). A guest link is for the Remote app's HTTP screen actions only; the socket stays for devices and users.
