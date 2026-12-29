# The drop-in image: same entrypoint, user and layout as mongodb/mongodb-community-search.
# Build it with scripts/image.sh, which compiles the binary first and gives the base image.
ARG BASE
FROM $BASE
WORKDIR /
COPY mongot /mongot-on-prem/mongot
COPY config.default.yml /mongot-on-prem/config.default.yml
COPY licenses /mongot-on-prem/licenses
LABEL conformance.test-overrides=1
# Java's image has no health check. This one asks /health at the address of the same config file;
# a container with its own --config or command line should set its own --health-cmd.
HEALTHCHECK --interval=10s --timeout=6s --start-period=60s --retries=3 \
  CMD ["/mongot-on-prem/mongot", "--config", "/mongot-on-prem/config.default.yml", "--internalHealthCheck"]
ENTRYPOINT ["sh", "-c", "/mongot-on-prem/mongot --config /mongot-on-prem/config.default.yml"]
