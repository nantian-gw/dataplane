# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Security

- Upgrade wasmtime to 48.0.11 to address the 2026-12-04 security advisories (RUSTSEC-2026-0637 through RUSTSEC-2026-0644).

### Added

- Initial open-source release of Nantian Gateway Data Plane
- HTTP/gRPC proxy runtime based on Pingora
- AI Gateway with multi-format support (OpenAI, Anthropic, Ollama)
- Wasm plugin engine (wasmtime 48.0.11)
- TCP/UDP/TLS stream proxy
- xDS client for control plane integration
- Docker image build and release automation