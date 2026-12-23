# syntax=docker/dockerfile:1
# Build from the repository root:
#   docker build -f deploy/Dockerfile -t vicenet-server .

FROM rust:1-slim-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY examples ./examples
RUN cargo build --release -p vice-net-server --bin vice-server

FROM debian:bookworm-slim
RUN useradd --system --home-dir /opt/vicenet --shell /usr/sbin/nologin vicenet
COPY --from=build /src/target/release/vice-server /usr/local/bin/vice-server
COPY --from=build /src/examples/resources /opt/vicenet/resources
# The rp example persists profiles under its own resource folder.
RUN mkdir -p /opt/vicenet/resources/rp/data && chown -R vicenet:vicenet /opt/vicenet
USER vicenet
WORKDIR /opt/vicenet
EXPOSE 7777/udp
EXPOSE 7777/tcp
ENTRYPOINT ["vice-server"]
CMD ["--bind", "0.0.0.0:7777", "--resources", "/opt/vicenet/resources", "--protect-state", "job,cash,bank,inventory", "--client-downloads"]
