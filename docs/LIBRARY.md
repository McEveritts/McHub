# Native Library, Remote Control & Remote Subtitles (Jellyfin 12.4 Contract)

This note records the Jellyfin 12.4 endpoint shapes verified against the local test server
(`~/.cache/mchub-jellyfin`, `http://127.0.0.1:8096`) and the shared rules enforced by McHub's
`/api/hub/library/*`, `/api/hub/media/remote/*`, and `/api/hub/media/{item_id}/subtitles/*`
handlers.

## Security Rule: User Token Only

Every upstream Jellyfin request made by the Library, Play on TV, and Remote Subtitle handlers MUST
authenticate with the caller's own Jellyfin session token (`Authorization: MediaBrowser ..., Token="<user_token>"`
via `crate::jellyfin::build_auth_header`). Never fall back to `JELLYFIN_API_KEY` or an admin token,
so Jellyfin parental controls, per-user library permissions, and `EnableSubtitleManagement` policy
checks are always enforced upstream.

## Verified Jellyfin 12.4 Endpoints

### Library Discovery & Title Detail

- **`GET /UserViews?userId={uid}`** — HTTP 200 `{ Items: [{ Id, Name, CollectionType, Type }] }`.
  McHub exposes only `movies`, `tvshows`, and `boxsets` views (skipping `livetv`, `music`, `books`,
  `photos`, and other unsupported collection types).
- **`GET /Items?userId={uid}&IncludeItemTypes=...&Recursive=true&SortBy=...&SortOrder=...&Filters=...&ParentId=...&GenreIds=...&StartIndex=...&Limit=...`**
  — HTTP 200 `{ Items: [...], TotalRecordCount }`.
  - Verified `SortBy` values: `SortName`, `DateCreated`, `PremiereDate`, `CommunityRating`, `Runtime`.
  - Verified `SortOrder` values: `Ascending`, `Descending`.
  - Verified `Filters` values: `IsUnplayed`, `IsPlayed`, `IsResumable`, `IsFavorite`.
  - Item DTO includes `Id`, `Name`, `Type`, `ProductionYear`, `RunTimeTicks`, `CommunityRating`,
    `OfficialRating`, `Genres`, `Overview`, `ImageTags`, `BackdropImageTags`, `UserData`,
    `ChildCount`, `RecursiveItemCount`, and `LocationType`.
- **`GET /Genres?userId={uid}&IncludeItemTypes=...&ParentId=...`** — HTTP 200 `{ Items: [{ Id, Name }] }`.
- **`GET /Items/{id}?userId={uid}&Fields=Overview,Genres,Taglines,People,MediaSources,MediaStreams,RemoteTrailers,LocalTrailerCount,Chapters,ProductionYear,PremiereDate,OfficialRating,CommunityRating,CriticRating,RunTimeTicks,UserData,ChildCount,RecursiveItemCount,Studios`**
  — HTTP 200 item detail DTO.
- **`GET /Items/{id}/LocalTrailers?userId={uid}`** — HTTP 200 JSON array `[JfItemDto, ...]`.
- **`GET /Items/{id}/Similar?userId={uid}&Limit=12`** — HTTP 200 `{ Items: [...] }`.
- **`GET /Shows/{id}/Seasons?userId={uid}&EnableUserData=true&Fields=Overview,UserData`**
  — HTTP 200 `{ Items: [...] }` with `IndexNumber` and `UserData.UnplayedItemCount`. Specials
  (`IndexNumber == 0`) are ordered last by McHub.
- **`GET /Shows/{id}/Episodes?userId={uid}&SeasonId={sid}&EnableUserData=true&Fields=Overview,MediaSources`**
  — HTTP 200 `{ Items: [...] }` with `LocationType` (`FileSystem` vs `Virtual`) and `UserData`.
- **`POST /UserFavoriteItems/{id}?userId={uid}`** / **`DELETE /UserFavoriteItems/{id}?userId={uid}`**
  — HTTP 200 returning `UserItemDataDto` (`PlaybackPositionTicks`, `PlayCount`, `IsFavorite`, `Played`,
  `PlayedPercentage`, `UnplayedItemCount`).
- **`POST /UserPlayedItems/{id}?userId={uid}`** / **`DELETE /UserPlayedItems/{id}?userId={uid}`**
  — HTTP 200 returning `UserItemDataDto`.

### Play on TV (Session Remote Control)

- **`GET /Sessions?controllableByUserId={uid}&activeWithinSeconds=960`** — HTTP 200 JSON array of
  `SessionInfoDto` (`Id`, `UserId`, `Client`, `DeviceName`, `DeviceId`, `SupportsRemoteControl`,
  `SupportsMediaControl`, `PlayableMediaTypes`, `NowPlayingItem`, `PlayState`).
  - McHub strictly filters returned sessions to `SupportsRemoteControl == true`,
    `UserId == auth.session.user.id` (prevents an admin token from controlling another user's TV),
    and excludes McHub web sessions (`Client` matching `"McHub"` / `"McHub Web"`, `DeviceName`
    matching `"McHub Web"`, or `DeviceId` starting with `"mchub-"`).
  - Every `play` and `command` request re-verifies ownership of `{session_id}` against the live
    filtered session list before dispatching upstream.
- **`POST /Sessions/{sid}/Playing?playCommand=PlayNow&itemIds={item_id}&startPositionTicks={ticks}`**
  — HTTP 204 on valid session, HTTP 404 for unknown session.
- **`POST /Sessions/{sid}/Playing/{Pause|Unpause|Stop}`** and
  **`POST /Sessions/{sid}/Playing/Seek?seekPositionTicks={ticks}`** — HTTP 204 on valid session,
  HTTP 404 for unknown session.

### Remote Subtitle Search & Download

- **`GET /Users/Me`** — HTTP 200 with `Policy.EnableSubtitleManagement` and `Policy.IsAdministrator`.
  McHub maps `can_manage_subtitles = Policy.EnableSubtitleManagement || Policy.IsAdministrator`.
- **`GET /Items/{id}/RemoteSearch/Subtitles/{lang}`** — HTTP 403 for unauthorized users (verified
  with `alice`), HTTP 200 JSON array `[RemoteSubtitleInfo, ...]` for authorized users (verified with
  `mchub-admin`).
- **`POST /Items/{id}/RemoteSearch/Subtitles/{subtitle_id}`** — triggers remote subtitle download
  (HTTP 204). McHub validates `subtitle_id` against `[A-Za-z0-9._-]{1,128}` and percent-encodes it.
