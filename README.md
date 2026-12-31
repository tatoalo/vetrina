<picture>
  <source media="(prefers-color-scheme: dark)" srcset="src/web/assets/logo-dark.svg">
  <img src="src/web/assets/logo-light.svg" alt="vetrina" width="300">
</picture>

vetrina keeps a Jellyfin 12 library looking alive. It runs as a small scheduler in its own container and talks to Jellyfin only through its REST API.

[![Vetrina’s Window shows recent library changes and compares current posters with the next rotation in Up Next](docs/dashboard.webp)](docs/dashboard.webp)

## What it does

- Rotating posters: each movie and series gets a pool of alternative posters from Jellyfin's own artwork providers, and a few titles move to their next poster on every run. New titles are looked up as they are added, stale pools re-check remote lists before rebuilding, and look-alikes are grouped so a new crop, size or title language is less likely to count as a poster change.
- AlternativeMoviePosters: an opt-in built-in provider searches alternativemovieposters.com for each title and adds matching poster art to its pool alongside Jellyfin's artwork providers.
- Seasonal collections: one collection per season, such as Christmas or Easter, that exists only while its dates are on, filled from MDBList lists, tags and named titles.
- Curated shelves: an optional language model sorts titles into seasons and builds a few themed shelves every week, each with a one-sentence blurb.
- Collection covers: every collection vetrina owns gets a 2x2 collage of its members' posters, changed weekly, and a description (the season's `overview` or the shelf's blurb). Collections are created locked, so Jellyfin cannot match them to an unrelated collection.
- The dashboard shows recent and upcoming changes and lets you compare posters, prioritize sources, and follow each curator review through to Jellyfin.

## Quick start

```yaml
services:
  vetrina:
    image: ghcr.io/tatoalo/vetrina:latest
    container_name: vetrina
    restart: unless-stopped
    read_only: true
    environment:
      VETRINA_JELLYFIN_API_KEY: ${VETRINA_JELLYFIN_API_KEY}
      VETRINA_MDBLIST_API_KEY: ${VETRINA_MDBLIST_API_KEY}
      VETRINA_LLM_API_KEY: ${VETRINA_LLM_API_KEY}
      VETRINA_IMAGE_API_KEY: ${VETRINA_IMAGE_API_KEY}
    volumes:
      - ./vetrina/vetrina.toml:/config/vetrina.toml:ro
      - ./vetrina/state:/state
```

```toml
timezone = "Europe/Rome"

[jellyfin]
url = "http://jellyfin:8096"
libraries = ["Movies", "Shows"]

[posters]
enabled = true
```

Secrets come only from the environment and are never printed: `VETRINA_JELLYFIN_API_KEY` is required, `VETRINA_MDBLIST_API_KEY` is for season lists, `VETRINA_LLM_API_KEY` is for the curator (optional for a local model server), `VETRINA_IMAGE_API_KEY` is only for a separate `curator.image_base_url`. The image runs as uid 1000, so `./vetrina/state` must belong to uid 1000. Try a module first with `docker exec vetrina /vetrina once posters --dry-run`.

## Commands

```
vetrina [--config <path>] <command>   config: --config, else $VETRINA_CONFIG, else /config/vetrina.toml
  run [--dry-run]              run the scheduler until SIGTERM or SIGINT
  once <job|all> [--dry-run]   run one job now, even if its module is off; `all` runs the enabled scheduled jobs
  jobs                         list the jobs, their schedules and next run times
  check                        validate the config and the connection to Jellyfin
  health                       exit 0 while the daemon's heartbeat is fresh
```

Jobs run one at a time. Manual jobs such as `posters.restore` and `posters.pools` run only through `once`. `VETRINA_LOG` sets the log level, for example `debug` or `info,vetrina::jellyfin=debug`.

## Configuration

The config is TOML; an unknown key is an error that names the key and line. `vetrina.example.toml` shows the keys with their defaults.

| Key | Default | Meaning |
| --- | --- | --- |
| `timezone` | `UTC` | zone for schedules and season dates |
| `state_dir` | `/state` | the only directory vetrina writes to |
| `dry_run` | `false` | log every change instead of making it |
| `jellyfin.url`, `jellyfin.libraries` | required | server address and the libraries vetrina may read and change |
| `posters.enabled`, `posters.schedule` | `false`, `30 4 * * *` | poster rotation and its cron schedule |
| `posters.added_schedule` | `*/10 * * * *` | when to look up poster pools for newly added titles |
| `posters.max_per_run`, `posters.cooldown_days` | `25`, `7` | most titles changed per run, days before a title changes again |
| `posters.pool_size` | `8` | remote candidates kept per title |
| `posters.languages` | `["en", ""]` | poster languages, `""` is textless; the first two share the pool three to one |
| `posters.provider_priority` | `["Fanart"]` | first sources in each language, overridden by a saved dashboard order |
| `posters.skip_tag` | `vetrina-skip` | titles with this tag are never changed |
| `posters.alternativemovieposters.enabled`, `posters.alternativemovieposters.max_search_pages` | `false`, `3` | opt-in scraper for alternativemovieposters.com and the most search pages read per title |
| `seasons.enabled`, `seasons.schedule` | `false`, `0 5 * * *` | seasonal collections |
| `[[seasons.season]]` | none | `key`, `name`, `overview`, `window` (`12-01..01-06` or `easter-14..easter+1`), `lists`, `tags`, `include`, `exclude` |
| `curator.enabled`, `curator.base_url`, `curator.model` | `false`, required | the language model curator, on any OpenAI compatible chat completions server |
| `curator.max_requests` | `20` | model request budget per job run. Automatic poster creation needs at least two |
| `curator.image_model` | unset | optional image model for automatic poster creation |
| `curator.image_api` | `"openrouter"` | `"openrouter"` for `/images` or `"openai"` for `/images/generations` |
| `curator.image_base_url` | unset | optional separate OpenAI compatible endpoint for the image request |
| `curator.image_timeout_secs` | `curator.timeout_secs` | time limit for the image request, 1 to 3600 seconds |
| `curator.headers` | empty | extra request headers; they may appear in logs, so keys belong in `VETRINA_LLM_API_KEY` |
| `covers.enabled`, `covers.schedule` | `true`, `15 5 * * *` | collection covers and descriptions |
| `web.enabled`, `web.listen` | `false`, `0.0.0.0:8080` | the dashboard |
| `web.actions` | `false` | allow pool refresh, priority edits, next-poster choices, poster blacklisting, the AlternativeMoviePosters switch and configured poster creation |

## Dashboard

With `web.enabled = true`, `vetrina run` serves the dashboard on `web.listen`. It can be added to the home screen as an app, with no offline mode because it shows live data.

- **Window** shows recent changes, Up Next and the two-week forecast. Use **Show previous** to compare the latest posters. Open the status control for the scheduler heartbeat and job times.
- **Wall** searches the library with `/`. Filter by state or sort by due date, then open a title to compare its current poster, next candidate and saved original. With actions on, choose **Set next** under any poster to override Up Next, **Apply now** to change it immediately, **Blacklist** to keep a poster out of rotation (restorable under the pool), or **Clear** to return to automatic rotation. When only one poster remains allowed in a title's pool, rotation leaves that title alone.
- **Collections** shows active seasonal windows, their members and the current weekly shelves.
- **Curator** appears when classification or shelves are enabled. It shows season scores before and after each review, including cleared matches. Weekly shelf history preserves the original lineup, blurb and model when available.
- **Activity** filters runs by job and error status. Dry runs are labeled separately.

[![Curator shows which titles joined the Christmas collection, how their scores changed and which rules applied](docs/curator.webp)](docs/curator.webp)

A score above the cutoff can still leave a title outside a collection. Explicit exclusions win, and a name, tag or list can qualify a title independently. Vetrina ties these rules and the confirmed outcome to the exact published review used by the season job. The evaluated count excludes cached results. A preview can populate the classification cache, so a later publication can change scores with zero new evaluations.

Curator history starts with the first review after upgrade. Older activity logs stay readable. The journal keeps up to 500 runs and 10,000 changes. Curator details have a separate 10,000-entry limit, so a busy review cannot push older activity out of the journal.

Each run retains up to 250 scores, 250 sync outcomes and 250 shelf events. Scores that cross the cutoff take priority, followed by other changed scores. The dashboard flags omissions and expired details. An unrecorded outcome means Vetrina lacks evidence of what happened in Jellyfin.

### Choose poster sources

Open **Window → Where posters come from → Edit priority**. Use the up and down buttons to reorder providers, then **Save priority**. **Restore configured order** followed by Save removes the dashboard override from `posters/priority.json`. The provider list includes configured names, AlternativeMoviePosters when enabled, and sources found in cached pools.

Fanart goes first by default. Within each preferred language, sources take turns and the best eligible poster from each goes first. Sources outside your list follow in order of available candidates. Set `provider_priority = []` to use that ordering for all sources. Language preferences, size rules and manual poster protection still apply.

Set `posters.alternativemovieposters.enabled = true` to search alternativemovieposters.com for each title (and its original title when needed). Vetrina reads at most `posters.alternativemovieposters.max_search_pages` result pages and stops as soon as it has enough matching posters. AlternativeMoviePosters art counts as English and follows the same width, language, look-alike and priority rules. It can also be switched in the dashboard under **Window → Where posters come from**. The dashboard choice overrides the config, is kept in `posters/sources.json` and marks cached pools for rebuild.

Vetrina uses the remote images Jellyfin reports, including artwork plugins. After enabling a new provider in Jellyfin, refresh one movie’s pool to check its artwork. Saving priority marks cached pools for rebuild. Wait for normal rotation or choose **Refresh every pool** to rebuild them together. Neither action replaces displayed artwork. A refresh runs under the job lock and appears in Activity.

### Choose the next poster

Open a title on the **Wall** and pick **Set next** under a poster to override its Up Next choice. The chosen poster is used on the title's next rotation, ahead of its cooldown, or apply it directly with **Apply now**. **Clear** restores automatic selection. A changed title still keeps vetrina's usual protection for locked, skipped and manually changed posters.

### Compare look-alikes

Open a title on the **Wall** and expand **Look-alikes set aside** below its pool. Each group shows the kept poster alongside the other versions, including their provider, language and dimensions. Open any poster for a full-size view. Use the arrows to compare versions and Escape to return. Window, Activity and refresh results show how many copies were set aside.

Vetrina prefers versions at least 1,000 pixels wide, then uses your language order, pixel count and finally provider priority to break ties. It also checks candidates against the artwork on display, including generated posters. A pool may have fewer than the configured number of posters when there aren’t enough distinct designs.

Pools rebuild once after upgrading. Vetrina checks up to five times the configured pool size per title, fetching up to four thumbnails at a time and caching fingerprints in `posters/prints.json`. Matching is best effort. Missing or unsupported thumbnails and substantially rearranged artwork can leave similar posters in a pool.

### Automatic poster creation

**AI poster creation is off by default.** Enable `posters.enabled`, `curator.enabled`, `web.enabled` and `web.actions`. Set `curator.model` to a chat model and `curator.image_model` to an image model. By default both requests go to `curator.base_url` with the configured headers and `VETRINA_LLM_API_KEY`. With `curator.image_base_url`, the image request goes there instead and carries only `VETRINA_IMAGE_API_KEY` if set, never the chat key or the configured headers. A self-hosted OpenAI compatible image server works with `image_api = "openai"`. The image endpoint must return a base64 JPEG or PNG in `data[0].b64_json`. See the [OpenRouter image API](https://openrouter.ai/blog/tutorials/image-generation/) for the default endpoint.

1. In **Window → AI poster creation**, check the models and switch generation on. This authorizes recurring model charges. The selection survives restarts in `posters/generation.json`. Changing the endpoint, model or image API requires a fresh opt-in.
2. Each scheduled poster run can create **at most one poster**. All due movies and series are eligible, including those with full pools. Vetrina follows the normal due order and skips titles it has already attempted. Manual runs, dry runs and pool refreshes never generate artwork.
3. The curator uses the title, year, type, genres and up to 1,600 characters of Jellyfin’s synopsis when available. It sends its art direction to the image model. Vetrina leaves out library IDs, file paths, tags and watch history. This takes one chat request and one image request. There are no prompts to write or styles to choose.
4. The new textless poster joins the title’s pool automatically after the run. It can appear on a later rotation under the same cooldown, lock, manual-change and original-backup rules. **Activity** records creation separately from a change on display.

Vetrina records the attempt before sending either request. A failed or interrupted attempt can still incur charges, so Vetrina won’t retry that title automatically while it remains tracked. If `curator.max_requests` is below two, generation pauses before either call.

Switching generation off stops new requests. Existing generated posters stay in rotation across pool refreshes. To remove one, open the title and choose **Withdraw** under the generated poster. The poster on display stays in place and Vetrina won’t generate another for that title while it remains tracked.

If a local poster is missing or its contents have changed, Vetrina skips it and tries another eligible candidate. Restore the original generated file or withdraw the poster. If cleanup fails after withdrawal, the poster stays out of rotation and Activity reports the leftover file.

## State and undo

- Vetrina stores its JSON state and images in `state_dir`. Local prints live in `posters/generated` with metadata in `posters/artwork.json`. Before a poster changes for the first time, the original is saved in `posters/originals` (about 1 MB per title), and nothing changes unless that copy is on disk. `vetrina once posters.restore` puts the originals back; disable `posters` first, or the next run starts rotating again. A title missing from the server for 30 days is forgotten with its original.
- A poster or cover changed by hand is left alone from then on. Locked titles are never changed.
- Only the allow-listed libraries are read and changed. The only thing vetrina deletes is a collection the same module created; it never deletes media and leaves alone a collection someone else made. Deleting the state directory makes it forget which collections it owns, and it then refuses to change them.
- `--dry-run` or `dry_run = true` leaves Jellyfin unchanged. Classification can still call the model and update local cache and journal files.

## Development

One Rust package: shared code in `src/`, one directory per module (`src/posters`, `src/seasons`, `src/curator`, `src/web`). A module exposes its `Config` table and `jobs(&Config) -> Vec<JobSpec>`. The checks are `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test`.

The end-to-end tests in `tests/e2e*.rs` run only when `VETRINA_E2E_JELLYFIN_URL` and `VETRINA_E2E_JELLYFIN_API_KEY` are set. They create and delete collections and swap posters, so never point them at a server you care about. Merges to `main` are released as `vYYYY.MM.DD` to `ghcr.io/tatoalo/vetrina`.
