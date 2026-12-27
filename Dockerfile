# Built against glibc: Wasmtime supports musl less well than pointsman's libraries do.
FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
# The git tag is the version (ADR 8); Cargo.toml and Cargo.lock hold a placeholder.
ARG VERSION=0.0.0
RUN sed -i "s/^version = \".*\"/version = \"$VERSION\"/" Cargo.toml \
    && sed -i "/^name = \"roundhouse\"\$/{n;s/.*/version = \"$VERSION\"/}" Cargo.lock \
    && cargo build --release --locked && mkdir /data

# No shell or package manager: only glibc, certificates, time zones and a user.
FROM gcr.io/distroless/cc-debian12:nonroot
LABEL org.opencontainers.image.source="https://github.com/marshalyard/roundhouse" \
      org.opencontainers.image.description="Runs functions on any runtime, starting with WebAssembly" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0"
COPY LICENSE-MIT LICENSE-APACHE /usr/share/doc/roundhouse/
COPY --from=build /src/target/release/roundhouse /usr/local/bin/roundhouse
# A volume mounted here takes this owner, so that it can be written to.
COPY --from=build --chown=65532:65532 /data /var/lib/roundhouse
USER 65532:65532
EXPOSE 8090
ENTRYPOINT ["/usr/local/bin/roundhouse"]
CMD ["run", "/etc/roundhouse/config.yaml"]
