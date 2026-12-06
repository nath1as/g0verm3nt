# agathodaemon Project Overview

## Description
A lean, personal, computer-wide AI Continuum harness in Rust, built on aexistence (cnt -> aex).

## Key Features
- Single always-on local daemon (agathodaemond) backed by aexistence's Present/History/Future ontology
- Cache-Aware Materializer that minimizes tokens and KV-cache cost (7.06x cheaper than naive fluid context)
- Support for multiple providers (Anthropic, OpenAI, Gemini, Synthetic, Local llama.cpp/vLLM/Ollama/Exo)
- Protected kernel with computer access through declarative policy rules
- Generic extension surface with lifecycle hooks
- Subagents and swarms support
- Terminal-first interface with TUI and CLI

## Main Architecture Components
- agd-aex - synchronous aexistence adapter
- agd-core - pure, zero-IO domain crate
- agd-providers - HTTP/SSE wire dialects for providers
- agd-runtime - Continuum Daemon and Linux Effectors
- agd-cli - CLI interface with TUI

## Data Model Shards
- continuum: Single-writer lifelong Present
- project_shards: Keyed by canonical git common-dir
- topic_shards: Cross-project research, specs, personal threads
- external_shards: Quarantined untrusted inputs
- agent_shards: Isolated subagent execution
- swarm_shards: Multi-worker coordination

## Main Directories
- crates/ - Rust workspace with 5 main crates
- golem/ - separate workspace for the client
- tools/ - smoke tests and evaluation scripts
- docs/ - documentation files
- eval/ - evaluation framework