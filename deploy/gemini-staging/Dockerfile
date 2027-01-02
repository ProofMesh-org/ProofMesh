# Context is the receiver's unpacked, allowlisted release. No npm/network on staging.
FROM node:24-bookworm-slim@sha256:57701ab7c5e907b8a28c043c4ae5dad66156fc2016bc05602f07d688cf2c0202
WORKDIR /srv/gemini
COPY --chown=node:node rootfs/srv/gemini/ ./
USER node
HEALTHCHECK --interval=30s --start-period=12s --start-interval=2s --timeout=6s CMD ["node", "smoke.mjs"]
ENTRYPOINT ["node", "gateway.mjs"]
