# Publishing Claude models

Hoshi reads `claude-models.json` from the default branch (`main`) and bundles a copy in each release. Update `updatedAt` in UTC when publishing a change. Run `cargo test -p hoshi-providers --lib claude::models` before merging.

## Withdrawing a publication

Restore the last known good model definitions, aliases, profiles and defaults. Set `updatedAt` to the current UTC time or the withdrawn publication's timestamp, whichever is later. A plain Git revert can restore an older timestamp that clients reject. A correction with an equal timestamp is accepted even if the withdrawn timestamp was accidentally set in the future.

Once the correction is on `main`, clients check again after an hour during normal refreshes or after five minutes when the picker opens. Offline clients keep the last validated copy. To reset a single installation immediately, close Hoshi, remove only `caches/claude-manifest.json` under its home and reopen it after the correction is published. Custom IDs live separately in `settings.claude-models.json`.
