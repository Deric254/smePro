# smePro in the DericBI ecosystem

smePro answers the shared capability card (`dericbi.ecosystem/1`) on its own local server, at any of
`/api/ecosystem/card`, `/.well-known/dericbi.json` or `/dericbi.json` (`src-tauri/src/ecosystem_card.rs`).

- Fixed text only: id `smepro`, name, this build's version, what it does and what it offers. No business data, no licence
  details, nothing that needs a login.
- It is answered before the licence gate, after the host and origin checks, so a copy that is not yet activated can still
  say what it is. Every other route stays behind the licence gate exactly as before.
- The server listens on `127.0.0.1` only. The card is therefore readable by a DericBI system on the same computer (for
  example the CRM linked to `http://127.0.0.1:8080`); it is not reachable from another machine, by design.
- Tests: `cargo test --lib ecosystem_card`.
