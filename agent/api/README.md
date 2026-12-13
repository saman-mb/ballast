# OpenAI-compatible model API

Optional signal/meta-filter client configured entirely inside `ballast` via an OpenAI-compatible `/v1/chat/completions` endpoint (`llama-server`, `ollama`, `mlx_lm.server`, `oMLX`, or a hosted API). When a provider credential is needed, it belongs in the macOS Keychain under the `ballast` service or an env var—separate from any broker key.

The client writes signals or meta-filter decisions using the versioned JSON schemas and returns. It never holds broker credentials or submits orders.
