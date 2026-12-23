# Image for a void hook whose agent is opencode, with a model of OpenRouter.
# See "Running the agent in a container" in docs/hooks.md. From the root of
# this repository:
#
#   docker build -t void-hook-opencode -f examples/hook-agent/Dockerfile .
#
# For another agent, keep the first stage and the first COPY: void needs its
# client in the image as `void`.

FROM rust:1.99.1-alpine3.24@sha256:44819b27be4c97b0e4d7203bd2e02c4820f97700211b6a37fb4c246a2de59383 AS client
COPY crates/void-hook-client /client
RUN cargo build --release --manifest-path /client/Cargo.toml

FROM node:24.24.0-trixie-slim@sha256:fc3d17e5f2086c620cceb5410af6a7b1e44e6e3079865fbd991101784c896fe6
COPY --from=client /client/target/release/void-hook-client /usr/local/bin/void
RUN npm install --global opencode-ai@1.19.6 && npm cache clean --force
COPY examples/hook-agent/opencode.json /etc/opencode-hook.json
COPY --chmod=755 examples/hook-agent/opencode-hook /usr/local/bin/opencode-hook
# Void starts the container as an unprivileged user, read-only but for /tmp.
ENV OPENCODE_CONFIG=/etc/opencode-hook.json \
    OPENCODE_DISABLE_AUTOUPDATE=1 \
    OPENCODE_DISABLE_MODELS_FETCH=1 \
    OPENCODE_DISABLE_LSP_DOWNLOAD=1
