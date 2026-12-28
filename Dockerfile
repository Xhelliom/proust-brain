FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
COPY seed seed
RUN cargo build --release --locked

FROM alpine:3
RUN apk add --no-cache git
COPY --from=build /src/target/release/proust-brain /usr/local/bin/
RUN install -d -o 10001 -g 10001 /data
USER 10001:10001
VOLUME /data
EXPOSE 8080 8081
CMD ["proust-brain"]
