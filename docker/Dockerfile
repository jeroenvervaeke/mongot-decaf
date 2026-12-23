# The drop-in image: same entrypoint, user and layout as mongodb/mongodb-community-search.
# Build it with scripts/image.sh, which compiles the binary first and gives the base image.
ARG BASE
FROM $BASE
WORKDIR /
COPY mongot /mongot-on-prem/mongot
COPY config.default.yml /mongot-on-prem/config.default.yml
COPY licenses /mongot-on-prem/licenses
LABEL conformance.test-overrides=1
ENTRYPOINT ["sh", "-c", "/mongot-on-prem/mongot --config /mongot-on-prem/config.default.yml"]
