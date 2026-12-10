# Changelog

All notable changes to this project are documented here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Changed
- Backend errors are now a typed `AppError` (thiserror) instead of bare strings; the UI still receives the same plain-text messages
- Multi-step commands (new/duplicated boards, duplicated cards, template use, sample data) run in a single transaction, so a failure can no longer leave half-created data
- Rust edition 2024, strict clippy lints, size-optimised release profile, and `Cargo.lock` committed for reproducible builds
- CI now runs clippy (warnings are errors) and the test suite

### Fixed
- Creating two backups with the same tag within one second (for example two quick sync pulls) failed with "output file already exists"
- Database errors while moving a list or reading notification counts were silently ignored; they are now reported
- A poisoned database lock no longer disables every later command
- Oversized attachments are rejected before being decoded; a failed attachment insert no longer leaves an orphan file
- Background notification failures are logged instead of discarded

### Added
- Unit tests for validation, dependency blocking, recurring cards, export/import round-trips and rollback, and the sync decision table

## [0.1.0] - Unreleased

### Added
- Workspaces, boards, lists and cards with pointer-based drag and drop
- Labels, checklists, attachments, comments, activity log, custom fields
- Recurring cards, dependencies, priorities, due and start dates, time tracking
- Calendar, timeline and milestones
- Configurable home dashboard, quick capture inbox, focus timer
- Saved filters, global search, archived cards screen, right-click menus
- Card templates, board duplication, Markdown board export
- JSON export/import, automatic and manual backups with restore
- Folder-based sync and daily desktop notifications
- Dark and light themes with a custom accent colour
- Web demo (runs entirely in the browser) and Windows installer
