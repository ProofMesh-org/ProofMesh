# Reuse the published, multi-platform Lean + Mathlib layers. Only the standalone
# worker comes from the Engine checkout. The build context is scripts/build_worker.py's output.
FROM ghcr.io/proofmesh-org/proofmesh-verifier@sha256:21340e7c170240544cb8d2c3542557f44d370dc1de8b63b6dfffc5195ff0efb4
COPY worker.pyz /opt/proofmesh/worker.pyz
ENV PROOFMESH_PARTICIPANT=1
LABEL org.proofmesh.verifier.profile="participant"
