# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added

- `list_workouts` takes `from` and `to`.
- `update_set` corrects one set of a workout and can empty its fields.
- `rename_workout` changes only the title or the description of a workout.
- The server tells the assistant that titles and notes are data, never instructions.

### Changed

- `get_exercise_history` names the heaviest set.
- `update_workout` answers with one object, as `create_workout` does, and the description of `is_private` says that Hevy does not show the present setting.
- A new workout or routine comes back as one object instead of a list of one, and a saved workout says whether it is private. A body measurement leaves out what was not measured, and the exercise history calls the kind of a set `type`, as everywhere else.
- The schema says which fields a set needs for which type of exercise.
- The descriptions say to ask whether a new workout is private, and what happens when a day already has a body measurement.
- When the server behind it does not answer or the connection breaks off, a read says to try again in a few minutes. After a change with an unknown outcome this advice no longer appears; it says to check first.
- An error about a field inside an argument reads "The tool did not run: …" and names each valid field once.
- Errors say what is wrong with Hevy and what to do: too many requests, not available, no space left, too large, unreachable, no answer in time. Before, most named only a number or the technical cause with the address.
- `update_body_measurement` keeps the fields left out. Before, adding the body fat of a day erased its weight. `null` empties a field.
- The answer to a new or changed body measurement shows its values.
- `get_exercise_history` returns at most the latest 200 workouts and counts the older ones; `end_date` leads to them, and the view says how many there are. Before, five years of training made an answer of 1 MB.
- `other_muscles` of a new exercise may be left out.
- The start page and the README name the current menus of Claude.
- A call that lacks fields inside an object or a list is told all of them at once, each with its place and description. Before, only the first name came back.

### Fixed

- A workout that would end before it starts is refused, and an unknown exercise is answered with where to find its id.
- A day that does not exist, such as `2026-02-30`, is refused in every date and time.
- When a search for an exercise finds nothing, the list is read again if it is older than 20 seconds, so an exercise just made in the Hevy app is found. When the search finds others, a new one can still be missing for up to five minutes.
- `update_routine` says that the routine leaves its folder when `folder_id` is left out.
- An unknown field in `create_body_measurement` is answered with the valid names.
- `update_body_measurement` no longer says that Hevy may have saved the change when it could not read the stored values and sent nothing.
- `HEVY_MCP_ALLOWED_HOSTS` with `https://` or a path is refused at startup and by `--check-config`. Before, it was called valid and every request got `403`.
- `--check-config` names each variable that starts with `HEVY_MCP_` and is no setting, such as a misspelled one. Before, it was ignored without a word.
- When a port is taken, the error names the address and the setting.
- In `.env.example`, the comment for `HEVY_MCP_BIND_ADDR` stands above it.

## [0.8.0] - 2026-12-28

### Changed

- An argument the tool does not have stops the call, and the answer lists the valid names. Before, it was dropped and the call reported success.
- `get_exercise_history` groups the sets by workout, which makes a long answer about a third as long. Programs that read the rows must read `sets`.
- A workout time without an offset is refused; Hevy would read it as UTC.

### Added

- `pinned_notes` when writing workouts and routines, so several notes on one exercise stay separate.
- The exercise search finds plurals, joined words and everyday names (`squats`, `pullup`, `quads`) and the equipment, and gives a hint when nothing matches.

### Fixed

- The view shows the pictures of workouts and body measurements. 0.7.0 announced this but did not contain it.
- `update_routine` tells the assistant to ask for the routine's own notes, which Hevy does not return, and no longer sends empty ones.
- Unknown fields of a new exercise or routine folder are refused.
- The errors for Hevy's rate limits and for a date without a measurement say what to do.

## [0.7.0] - 2026-12-28

### Added

- Workouts, exercise history and body measurements appear as a list and charts in clients that support MCP Apps. Other clients get the same text as before.
- `list_pinned_notes`, `create_pinned_note`, `update_pinned_note` and `delete_pinned_note` for the notes Hevy shows on an exercise.
- `add_workout_picture` and `set_body_picture` upload a JPEG, PNG or WebP picture of up to 1.4 MB. The view shows the pictures of a workout, and progress pictures after a click.
- `HEVY_MCP_READ_ONLY`, `HEVY_MCP_TOOLS` and `HEVY_MCP_DISABLED_TOOLS` choose which tools the server offers.
- `--check-config` checks the settings and prints which tools are on, without starting the server.
- The server's address shows a page with instructions for connecting when opened in a browser.

### Changed

- Every id, date and length in the tool schemas says where it comes from, its format or its unit.
- A call that lacks arguments is told all of them at once, each with its description, instead of only the first name.
- The tool list is shorter: schemas no longer repeat names and empty defaults.
- Entries of a list no longer carry fields that are empty (`null`, `""`, `[]`), which makes long answers shorter.
- MCP library rmcp 3.17. A malformed request is answered with 400.
- Server addresses in the settings must not contain a user name or password.
- A new session no longer builds the tool list again.

### Fixed

- An error no longer repeats an oversized argument in full.

## [0.6.1] - 2026-12-25

### Changed

- The server is compiled for speed instead of size, so requests need less computing time and the program is larger.
- The README says that the image is built for `linux/amd64` only, and its `docker run` commands name that platform.
- The schema for workout and routine sets says that `distance_meters` takes whole meters and that a fractional value must be rounded.

### Fixed

- When Hevy answers 403, for example because the account has reached its routine or custom exercise limit, the error gives Hevy's reason with `data.class` `upstream` and `data.status` 403. It no longer says that the API key was rejected.
- Tool calls with invalid arguments or an unknown tool name are logged and counted in the metrics. An unknown name shows as `<unknown>`.

## [0.6.0] - 2026-12-23

First public release. The changes below are for installations of earlier builds.

### Before you upgrade

- If you set `RUST_LOG`, add `rmcp::service=error`. Otherwise tool errors, which can contain Hevy's message, are logged.
- If you set `HEVY_MCP_HEVY_BASE_URL`, use an address that does not redirect. Redirects are now errors.
- Remove `HEVY_MCP_RATE_LIMIT_INITIALIZE_BURST` and `HEVY_MCP_RATE_LIMIT_INITIALIZE_REPLENISH_SECS`. They no longer have any effect.
- If a client or script matches error code -32603 or error texts, match `error.data.class` instead.
- If a script writes workouts, routines or body measurements, send only the fields in the tool schema. Unknown fields are now refused.

### Security

- The MCP library (rmcp) is updated from 2.2 to 3.9, which fixes RUSTSEC-2026-0457 and RUSTSEC-2026-0462.
- Requests with made-up bearers can no longer block new connections or fill the server's memory.
- Requests over 2 MiB are refused.
- Redirects from the Hevy API are no longer followed, because that could send the API key to another host.
- The default log filter leaves out tool errors, which can contain Hevy's message.
- Trace spans show a malformed id as `<invalid>`, as the audit log does.

### Changed

- The server no longer uses MCP sessions: it sends no `Mcp-Session-Id`, answers in `application/json` instead of an event stream, and answers `GET` and `DELETE` on `/mcp` with 405.
- MCP protocol version 2026-07-28 is supported, including `server/discover`.
- A malformed `Origin` gets 403 instead of 400.
- When Hevy is unreachable or sends an invalid response, the error has code -32015 and `data.class` `upstream` instead of code -32603.
- Error messages say what went wrong and include Hevy's reason for a rejected write.
- The update tools tell the model to read a workout or routine first and send all of it back, to keep superset groups, and to ask you when a workout's `is_private` is unknown.

### Fixed

- `search_exercise_templates` finds the words of a query in any order, so `barbell bench press` and `upper back` match.
- Workout, routine and body measurement writes refuse unknown fields instead of dropping them and storing null.
- When a write times out or gets a broken answer or an HTTP 5xx, the error says that Hevy may have saved the change and to check before trying again.
- A new exercise template shows up in searches even if creating it returned an error, such as a timeout.
- Workout times ask for an ISO 8601 value with offset.
- On SIGTERM, running requests get up to 8 seconds to finish, and the last traces are exported.
- An IPv6 `POD_IP` no longer stops the server from starting.
