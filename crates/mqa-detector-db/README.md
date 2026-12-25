# mqa-detector-db

[![crates.io](https://img.shields.io/crates/v/mqa-detector-db.svg)](https://crates.io/crates/mqa-detector-db) [![docs.rs](https://docs.rs/mqa-detector-db/badge.svg)](https://docs.rs/mqa-detector-db)

SQLite storage for mqa-detector: track checksums, analysis timestamps and stale-record purging.

Part of [mqa_detector](https://github.com/androxylo/mqa_detector); published so that the end-user binaries can be installed from crates.io. Its API follows the application's needs and is not yet stable.

## Usage

Open the database with `mqa_detector_db::Database` (read-write for scanning, `open_readonly` for inspection). It stores tracks, checksums and scores, handles schema migrations and purges stale records.

## Community

Official support forum: [diyAudio — roomfir Open-Source Crossover and Convolution Filter MCP AI Companion](https://www.diyaudio.com/community/threads/roomfir-open-source-crossover-and-convolution-filter-mcp-ai-companion.446986/)

## License

GPL-3.0-or-later. See [LICENSE](https://github.com/androxylo/mqa_detector/blob/main/LICENSE).
