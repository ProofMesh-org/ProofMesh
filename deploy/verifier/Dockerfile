# Reuse the published, multi-platform Lean + Mathlib layers. Only the static
# Rust pm-worker binary comes from the Engine checkout (context provides
# amd64/pm-worker and/or arm64/pm-worker matching TARGETARCH).
FROM ghcr.io/proofmesh-org/proofmesh-verifier@sha256:21340e7c170240544cb8d2c3542557f44d370dc1de8b63b6dfffc5195ff0efb4
ARG TARGETARCH
COPY --chmod=0555 ${TARGETARCH}/pm-worker /opt/proofmesh/pm-worker
COPY --chmod=0555 participant-entrypoint.sh /usr/local/bin/pm-worker-entrypoint
ENTRYPOINT ["/usr/local/bin/pm-worker-entrypoint"]
ENV PROOFMESH_PARTICIPANT=1
LABEL org.proofmesh.verifier.profile="participant"
