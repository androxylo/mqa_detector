# mqa-detector-mcp

[![crates.io](https://img.shields.io/crates/v/mqa-detector-mcp.svg)](https://crates.io/crates/mqa-detector-mcp) [![docs.rs](https://docs.rs/mqa-detector-mcp/badge.svg)](https://docs.rs/mqa-detector-mcp)

Read-only Model Context Protocol (MCP) stdio server for querying mqa-detector scan results.

Part of [mqa_detector](https://github.com/androxylo/mqa_detector); published so that the end-user binaries can be installed from crates.io. Its API follows the application's needs and is not yet stable.

## Usage

**Library crate only:** install the `mqa-detector` binary (`cargo install mqa-detector --locked` or `cargo binstall mqa-detector`) and run `mqa-detector mcp`. Installing `mqa-detector-mcp` directly installs no executable.

`mqa_detector_mcp::run_stdio_server(db_path)` serves six read-only tools over stdio for an AI assistant; the `mqa-detector mcp` subcommand calls it.

## Community

Support forum: [diyAudio — author's support thread (shared with roomfir)](https://www.diyaudio.com/community/threads/roomfir-open-source-crossover-and-convolution-filter-mcp-ai-companion.446986/)

## License

GPL-3.0-or-later. See [LICENSE](https://github.com/androxylo/mqa_detector/blob/main/LICENSE).
