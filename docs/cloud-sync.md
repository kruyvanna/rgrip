# Cloud sync

Settings → **Cloud sync…** keeps connections, folders, settings, saved
queries, slash commands and diagram layouts in step across machines.

- The setup is read into one bundle, encrypted with your passphrase
  (Argon2id + ChaCha20-Poly1305) and stored as `rgrip-sync.bin` in Google
  Drive's hidden app-data folder. Drive only ever sees ciphertext.
- A fingerprint of the content is stored with the file, so rgrip can tell
  "only this Mac changed", "only the cloud changed" or "both" without
  downloading. Both → you choose which side to keep.
- A download first saves what it replaces in `sync-backup/` (last 5).
- The passphrase and the Google tokens are kept in the macOS Keychain (item
  `dev.rgrip.rgrip.cloud-sync`). `sync.toml` (0600) holds only the account
  email and the last-synced fingerprint. If the Keychain can't be used, the
  secrets stay in `sync.toml` instead, and move to the Keychain on the next
  save. An older `sync.toml` that holds them is migrated the same way.

## Setting up the Google client (maintainers)

1. In Google Cloud, create a project and enable the **Google Drive API**.
2. Configure the OAuth consent screen; add the scope
   `https://www.googleapis.com/auth/drive.appdata` (plus `openid`, `email`).
3. Create an OAuth client of type **Desktop app**.
4. Build with `RGRIP_GOOGLE_CLIENT_ID` and `RGRIP_GOOGLE_CLIENT_SECRET` set
   (or set them in the environment at run time). Google doesn't treat a
   desktop client's secret as confidential.

Sign-in uses a loopback redirect (`http://127.0.0.1:<port>`) with PKCE.
