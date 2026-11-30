#!/usr/bin/env bash
# Smoke test against a live server. Usage: BASE=http://localhost:8420 TOKEN=<bootstrap> scripts/smoke.sh
# With default storage configured it also uploads a file to the bucket; without, it checks that uploads are refused.
set -euo pipefail

BASE="${BASE:-http://localhost:8420}"
TOKEN="${TOKEN:-}"
if [ -z "$TOKEN" ] && [ -n "${DATA_DIR:-}" ]; then TOKEN="$(cat "$DATA_DIR/bootstrap-token")"; fi
[ -n "$TOKEN" ] || { echo "set TOKEN or DATA_DIR" >&2; exit 2; }

tmp="$(mktemp)"; file="$(mktemp)"; trap 'rm -f "$tmp" "$file"' EXIT
auth=(-H "Authorization: Bearer $TOKEN")
json=(-H "Content-Type: application/json")

# req METHOD PATH EXPECTED_STATUS [curl args...]; prints body
req() {
  local method="$1" path="$2" want="$3"; shift 3
  local code
  code="$(curl -sS -o "$tmp" -w '%{http_code}' -X "$method" "$BASE$path" "$@")"
  if [ "$code" != "$want" ]; then
    echo "FAIL $method $path: got $code, want $want" >&2; cat "$tmp" >&2; echo >&2; exit 1
  fi
  cat "$tmp"
}

info="$(req GET /v1/info 200)"
echo "info:     $(jq -c '{slug, version, server_id}' <<<"$info")"
org="$(req GET /v1/me/organizations 200 "${auth[@]}" -H "X-Organization: $(jq -r .server_id <<<"$info")")"
jq -e '(.organizations | length == 1) and .can_create == false' <<<"$org" >/dev/null
echo "org:      $(jq -c '.organizations[0] | {name, role}' <<<"$org")"
req GET /v1/teams 404 "${auth[@]}" -H "X-Organization: not-this-org" | jq -e '.code == "organization_not_found"' >/dev/null

team="$(req POST /v1/teams 201 "${auth[@]}" "${json[@]}" -d '{"name":"Smoke '"$RANDOM"'"}' | jq -r .id)"
echo "team:    $team"
content_group="$(req POST /v1/content-groups 201 "${auth[@]}" "${json[@]}" -d '{"name":"smoke-'"$RANDOM"'"}' | jq -r .id)"
req PUT "/v1/teams/$team/content-groups" 200 "${auth[@]}" "${json[@]}" -d '{"content_group_ids":["'"$content_group"'"]}' >/dev/null
echo "content group: $content_group"

head -c 4096 /dev/urandom > "$file"
sha="$(shasum -a 256 "$file" | cut -d' ' -f1)"
storage="$(req GET /v1/libraries/managed 200 "${auth[@]}" | jq 'has("s3")')"

folder="$(req POST /v1/media-folders 201 "${auth[@]}" "${json[@]}" \
  -d '{"library_id":"managed","name":"Smoke '"$RANDOM"'"}' | jq -r .id)"
req PUT "/v1/libraries/managed/teams" 200 "${auth[@]}" "${json[@]}" -d '{"team_ids":["'"$team"'"]}' >/dev/null
echo "folder:   $folder"
upload='{"folder_id":"'"$folder"'","name":"smoke.png","sha256":"'"$sha"'","size":4096,"mime":"image/png"}'
media="" items='[]' assets=0
if [ "$storage" = true ]; then
  up="$(req POST /v1/media/uploads 200 "${auth[@]}" "${json[@]}" -d "$upload")"
  headers=()
  while IFS= read -r h; do headers+=(-H "$h"); done < <(jq -r '.headers | to_entries[] | "\(.key): \(.value)"' <<<"$up")
  curl -sSf -o /dev/null -X PUT "${headers[@]}" --data-binary @"$file" "$(jq -r .url <<<"$up")"
  media="$(req POST /v1/media 201 "${auth[@]}" "${json[@]}" \
    -d '{"folder_id":"'"$folder"'","name":"smoke.png","kind":"image","sha256":"'"$sha"'","mime":"image/png"}' | jq -r .id)"
  req GET "/v1/blobs/$sha" 302 "${auth[@]}" >/dev/null
  items='[{"kind":"image","media_id":"'"$media"'"}]' assets=1
  echo "media:    $media (uploaded to the bucket)"
else
  req POST /v1/media/uploads 422 "${auth[@]}" "${json[@]}" -d "$upload" | jq -e '.code == "storage_not_configured"' >/dev/null
  echo "media:    no storage configured, upload refused"
fi

playlist="$(req POST /v1/playlists 201 "${auth[@]}" "${json[@]}" \
  -d '{"team_ids":["'"$team"'"],"name":"Smoke","items":'"$items"'}' | jq -r .id)"
req PUT "/v1/playlists/$playlist/content-groups" 200 "${auth[@]}" "${json[@]}" -d '{"content_group_ids":["'"$content_group"'"]}' >/dev/null
echo "playlist: $playlist"

pairing="$(req POST /v1/pairing 201 "${json[@]}" -d '{"model":"smoke"}')"
code="$(jq -r .code <<<"$pairing")"; pid="$(jq -r .pairing_id <<<"$pairing")"; secret="$(jq -r .secret <<<"$pairing")"
req GET "/v1/pairing/$pid?secret=$secret" 200 | jq -e '.status == "pending"' >/dev/null
screen="$(req POST /v1/pairing/claim 201 "${auth[@]}" "${json[@]}" \
  -d '{"code":"'"$code"'","name":"Smoke TV","content_group_ids":["'"$content_group"'"],"playlist_id":"'"$playlist"'"}' | jq -r .id)"
poll="$(req GET "/v1/pairing/$pid?secret=$secret" 200)"
device_token="$(jq -r .device_token <<<"$poll")"
[ "$device_token" != "null" ] || { echo "FAIL no device token" >&2; exit 1; }
req GET "/v1/pairing/$pid?secret=$secret" 200 | jq -e '.device_token == null' >/dev/null
echo "screen:   $screen (paired)"

manifest="$(req GET /v1/device/manifest 200 -H "Authorization: Bearer $device_token")"
jq -e '.assets | length == '"$assets" <<<"$manifest" >/dev/null
echo "manifest: $(jq -c '{screen_name, version: .playlist.version, assets: [.assets[].path]}' <<<"$manifest")"

etag="$(curl -sS -o /dev/null -D - "$BASE/v1/device/manifest" -H "Authorization: Bearer $device_token" \
  | tr -d '\r' | awk 'tolower($1) == "etag:" { print $2 }')"
[ -n "$etag" ] || { echo "FAIL no ETag on /v1/device/manifest" >&2; exit 1; }
req GET /v1/device/manifest 304 -H "Authorization: Bearer $device_token" -H "If-None-Match: $etag" >/dev/null
req DELETE "/v1/screens/$screen" 204 "${auth[@]}" >/dev/null
req DELETE "/v1/playlists/$playlist" 204 "${auth[@]}" >/dev/null
[ -z "$media" ] || req DELETE "/v1/media/$media" 204 "${auth[@]}" >/dev/null
req DELETE "/v1/media-folders/$folder" 204 "${auth[@]}" >/dev/null
req DELETE "/v1/teams/$team" 204 "${auth[@]}" >/dev/null
req DELETE "/v1/content-groups/$content_group" 200 "${auth[@]}" >/dev/null
echo "smoke OK"
