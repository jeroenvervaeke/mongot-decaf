# The drop-in image: same entrypoint, user and layout as mongodb/mongodb-community-search.
# Build it with scripts/image.sh, which compiles the binary first.
FROM debian:bookworm-slim
WORKDIR /
COPY mongot /mongot-on-prem/mongot
COPY config.default.yml /mongot-on-prem/config.default.yml
LABEL conformance.test-overrides=1
ENTRYPOINT ["sh", "-c", "/mongot-on-prem/mongot --config /mongot-on-prem/config.default.yml"]
