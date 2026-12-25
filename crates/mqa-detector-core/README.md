# mqa-detector-core

[![crates.io](https://img.shields.io/crates/v/mqa-detector-core.svg)](https://crates.io/crates/mqa-detector-core) [![docs.rs](https://docs.rs/mqa-detector-core/badge.svg)](https://docs.rs/mqa-detector-core)

FLAC streaming decoder, checksums, audio-quality detectors (MQA, surround, clipping, upsampling, dynamic range) and scoring engine for mqa-detector.

Part of [mqa_detector](https://github.com/androxylo/mqa_detector); published so that the end-user binaries can be installed from crates.io. Its API follows the application's needs and is not yet stable.

## Usage

Call `mqa_detector_core::detectors::analyze_flac_file(path)` to analyse a FLAC file in a single streaming pass (checksums, metrics, detections) and the scoring engine to turn the results into a 0-100 score and A-F grade.

## Community

Official support forum: [diyAudio — roomfir Open-Source Crossover and Convolution Filter MCP AI Companion](https://www.diyaudio.com/community/threads/roomfir-open-source-crossover-and-convolution-filter-mcp-ai-companion.446986/)

## License

GPL-3.0-or-later. See [LICENSE](https://github.com/androxylo/mqa_detector/blob/main/LICENSE).
