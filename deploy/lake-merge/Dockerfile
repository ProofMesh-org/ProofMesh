# Reuse the published, multi-platform Lean v4.36.0 + prewarmed Mathlib layers
# (same base digest as deploy/verifier/Dockerfile). Zero RUN instructions so
# dual-arch `docker buildx build --platform linux/amd64,linux/arm64` needs no
# QEMU emulation. Build context provides:
#   - amd64/pm-lake-merge and/or arm64/pm-lake-merge (matching TARGETARCH)
#   - lake-merge-lean-path (authoritative LEAN_PATH for /project)
#   - entrypoint.sh
#   - work/ (empty directory to initialize /work owned by UID/GID 1000)
FROM ghcr.io/proofmesh-org/proofmesh-verifier@sha256:21340e7c170240544cb8d2c3542557f44d370dc1de8b63b6dfffc5195ff0efb4
ARG TARGETARCH
COPY --chown=1000:1000 --chmod=0755 work /work
COPY --chmod=0555 ${TARGETARCH}/pm-lake-merge /opt/proofmesh/pm-lake-merge
COPY --chmod=0444 lake-merge-lean-path /opt/proofmesh/lake-merge-lean-path
COPY --chmod=0555 entrypoint.sh /usr/local/bin/pm-lake-merge-entrypoint
USER verifier
WORKDIR /work
ENTRYPOINT ["/usr/local/bin/pm-lake-merge-entrypoint"]
CMD ["daemon"]
LABEL org.proofmesh.verifier.profile="lake-merge"
