# Ultraroute Changelog

All notable changes to **Ultraroute** are documented here.

---

## [v3.0.0] - 2026-12-22

### Changed

- Rebranded the dashboard, login screen, PWA icons, favicon, and documentation as **Ultraroute**.
- Removed the legacy donation buttons, links, and QR showcase.
- Added vector logos for all built-in providers missing icons (Agnes AI, ElectronHub, API Airforce, B.AI, Kenari, FreeModel, OrcaRouter, AnyAPI, Plugsky, LLM.kiwi, DeepInfra, SambaNova, Novita AI, Scaleway AI, GitLab Duo, Vercel AI Gateway).
- Added provider filters for connection state (`All`, `Connected`, `Not Connected`) and category (`Free`, `Paid / API Key`, `OAuth`, `Cookies`, `Custom`).
- Added OmniRoute-parity provider integration batch covering Qoder PAT validation, CodeBuddy, xAI deduplication, GitLab Duo, iFlow, Kiro, DeepInfra, SambaNova, Novita AI, and Scaleway AI.

### Deployment

- Single-service deployment serving the compiled React frontend and Express backend on port `3000`.
- Supports PostgreSQL (`DATABASE_URL`) and SQLite (`DATA_DIR`).
