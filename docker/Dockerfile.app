# Application image: the llm-benchmark binary plus the agent CLI.
#
# The binary is compiled on the k3s job pod (Ubuntu resolute, glibc 2.39), so the runtime base is
# trixie (glibc 2.41) rather than the agent image's bookworm (glibc 2.36). The app does not need to
# share the agent image's base or the runner sandbox's base: pi is copied out of the agent image
# and runs on trixie.
#
# It is used once in the cluster: the dashboard Deployment runs `llm-benchmark web` from it. The
# harness stays in the app pod and drives each exercise Job with the kube exec API; it is never
# injected into the sandbox (the agent image is).
#
# pi is inherited from the agent image on purpose: ResultService shells out to `pi --export` on
# demand for historical JSONL traces that have no HTML, and the dashboard must keep serving them.
#
# The binary is supplied as a named build context (`--build-context bin=target/release`) so the
# docker/ build context stays small — target/ is gigabytes.

ARG AGENT_IMAGE
ARG APP_BASE_IMAGE

FROM ${AGENT_IMAGE} AS agent
FROM ${APP_BASE_IMAGE}

ARG RUNNER_VERSION
LABEL org.opencontainers.image.title="llm-benchmark app" \
      org.opencontainers.image.version="${RUNNER_VERSION}" \
      org.opencontainers.image.description="llm-benchmark dashboard + harness binary, with the agent CLI"

# trixie-slim carries no CA bundle, and the dashboard talks HTTPS to llama-swap and Forgejo.
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

# pi and its extensions, at the paths pi.rs expects: /opt/pi on PATH, and the extensions under
# /usr/lib/node_modules (the npm global root the binary hardcodes).
COPY --from=agent /opt/pi /opt/pi
COPY --from=agent /opt/agent-ext/lib/node_modules /usr/lib/node_modules
ENV PATH="/opt/pi:$PATH"

# --chmod: a named local build context carries contents but not the executable bit.
COPY --chmod=755 --from=bin /llm-benchmark /usr/local/bin/llm-benchmark

# No in-image smoke run here: the binary has to be a Linux build, and this Dockerfile is also built
# from a macOS checkout where target/release/llm-benchmark is a Mach-O binary that cannot execute
# inside the image. CI builds it on a Linux job pod and smoke-tests it there before the image is
# assembled (see .forgejo/workflows/docker.yml).

# The web server binds 0.0.0.0 and has no authentication; it is meant to sit behind the cluster's
# ingress on the LAN. See docs/K8S_MIGRATION.md.
CMD ["llm-benchmark", "web"]
