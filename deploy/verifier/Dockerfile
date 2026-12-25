# Reuse the published, multi-platform Lean + Mathlib layers. Only the static
# Rust pm-worker binary comes from the Engine checkout (context provides
# amd64/pm-worker and/or arm64/pm-worker matching TARGETARCH).
FROM ghcr.io/proofmesh-org/proofmesh-verifier@sha256:21340e7c170240544cb8d2c3542557f44d370dc1de8b63b6dfffc5195ff0efb4
ARG TARGETARCH
ARG PROJECT_REVISION=""
RUN if [ -n "${PROJECT_REVISION}" ]; then \
        [ "${#PROJECT_REVISION}" -eq 40 ] \
        && printf '%s\n' "${PROJECT_REVISION}" | grep -Eq '^[a-f0-9]{40}$' \
        && rm -f /project/.proofmesh-revision \
        && printf '%s\n' "${PROJECT_REVISION}" > /project/.proofmesh-revision \
        && chmod 0444 /project/.proofmesh-revision; \
    fi \
    && test -f /project/.proofmesh-revision \
    && test "$(wc -l < /project/.proofmesh-revision)" -eq 1 \
    && rev="$(cat /project/.proofmesh-revision)" \
    && test "${#rev}" -eq 40 \
    && printf '%s\n' "$rev" | grep -Eq '^[a-f0-9]{40}$'
COPY --chmod=0555 ${TARGETARCH}/pm-worker /opt/proofmesh/pm-worker
COPY --chmod=0555 participant-entrypoint.sh /usr/local/bin/pm-worker-entrypoint
ENTRYPOINT ["/usr/local/bin/pm-worker-entrypoint"]
ENV PROOFMESH_PARTICIPANT=1
LABEL org.proofmesh.verifier.profile="participant"
