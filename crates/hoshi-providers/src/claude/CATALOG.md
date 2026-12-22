# Publishing Claude models

Hoshi reads `claude-models.json` from the default branch (`main`) and bundles a copy in each release. Update `updatedAt` in UTC when publishing a change. Run `cargo test -p hoshi-providers --lib claude::models` before merging.

## Withdrawing a publication

Restore the last known good model definitions, aliases, profiles and defaults. Set `updatedAt` strictly later than the withdrawn publication. Clients reject an older timestamp, changed content at the same timestamp, and timestamps more than one day ahead of the client clock. A plain Git revert can leave affected clients on the withdrawn version.

Once the correction is on `main`, clients check again after an hour during normal refreshes or after five minutes when the picker opens. Rejected JSON manifests are retried after one hour. Network failures are retried after five minutes. Offline clients keep the last validated copy. To reset a single installation immediately, close Hoshi, remove only `caches/claude-manifest.json` under its home and reopen it after the correction is published. Custom IDs live separately in `settings.claude-models.json`.
