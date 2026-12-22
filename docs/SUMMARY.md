# Summary

[Introduction](introduction.md)

# Getting started

- [Installation](getting-started/installation.md)
- [Quickstart](getting-started/quickstart.md)
- [Configuration basics](getting-started/configuration.md)

# Chat

- [Chat completions](chat/completions.md)
- [Streaming](chat/streaming.md)
- [Vision (image input)](chat/vision.md)
- [Tool calling](chat/tool-calling.md)

# Embeddings

- [Embeddings](embeddings/embeddings.md)
- [Batching](embeddings/batching.md)
- [Multimodal embeddings](embeddings/multimodal.md)

# Reranking

- [Reranking](reranking/reranking.md)

# Decisions (typed answers)

- [Decisions](decisions/decisions.md)

# Image generation

- [Image generation](images/generation.md)
- [Image edits](images/edits.md)
- [Image rescaling](images/rescaling.md)

# Speech to text

- [Speech to text](audio/transcriptions.md)

# OCR

- [OCR](ocr.md)

# Routing

- [Virtual models](virtual-models.md)

# Operations

- [Token accounting & cost](operations/token-accounting.md)
- [Metrics & dashboards](operations/metrics.md)
- [Logging](operations/logging.md)
- [Usage log & multi-tenant metadata](operations/usage-log.md)
- [Keys, quotas & budgets](operations/keys-budgets.md)
- [Lab integration](operations/lab-integration.md)
- [Config source modes](operations/config-modes.md)
- [Resilience tuning](operations/resilience.md)
- [Deployment](operations/deployment.md)
- [Upgrades](operations/upgrades.md)
- [Model release watcher](operations/model-watch.md)

# Examples

- [Examples](examples.md)

# Reference

- [HTTP API (OpenAPI)](api.md)
- [Providers](providers.md)
- [Error codes](errors.md)
- [Performance baseline](perf-baseline.md)

# Architecture decisions

- [001 - Crate & lib naming](adr/001-crate-and-lib-naming.md)
- [002 - Request metadata header](adr/002-request-metadata-header.md)
- [003 - Token accounting](adr/003-token-accounting.md)
- [004 - Streaming passthrough](adr/004-streaming-passthrough.md)
- [005 - Resilience execution](adr/005-resilience-execution.md)
- [006 - Client cancellation error code](adr/006-client-cancellation-error-code.md)
- [007 - Accounting refinements](adr/007-accounting-refinements.md)
- [008 - Hot reload auth & DB key rotation](adr/008-hot-reload-auth-and-db-key-rotation.md)
- [009 - Shared parent budgets](adr/009-shared-parent-budgets.md)
- [010 - Operator console and fleet control](adr/010-operator-console-and-fleet-control.md)
- [011 - Outbound webhooks for budget events](adr/011-budget-webhooks.md)
- [012 - Config source abstraction](adr/012-config-source-abstraction.md)
- [013 - SystemOne capability](adr/013-systemone-capability.md)
- [014 - Virtual models](adr/014-virtual-models.md)
- [015 - Lab integration](adr/015-lab-integration.md)
- [016 - The developer role and upstream error detail](adr/016-developer-role-and-upstream-error-detail.md)
- [017 - Decisions capability](adr/017-decisions-capability.md)
- [018 - Team provider keys and bandwidth billing](adr/018-team-provider-keys-and-bandwidth.md)
- [020 - Sub-groups under a team's lease](adr/020-team-sub-groups.md)
- [021 - Upstream cold-start retry](adr/021-upstream-cold-start-retry.md)
- [022 - Account virtual models](adr/022-account-virtual-models.md)
- [023 - Admin listing pagination](adr/023-admin-listing-pagination.md)
- [024 - Image generation capability](adr/024-image-generation-capability.md)
- [025 - Image edits](adr/025-image-edits.md)
- [026 - Speech to text capability](adr/026-speech-to-text-capability.md)
- [027 - OCR capability](adr/027-ocr-capability.md)
- [028 - Google Gemini decision models](adr/028-google-decisions.md)
- [029 - Project groups](adr/029-project-groups.md)
- [031 - Rescaling images before they are sent](adr/031-image-rescaling.md)

# Project

- [Backlog](backlog.md)
- [Contributing](contributing.md)
