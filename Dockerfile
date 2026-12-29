FROM rust:1-bookworm AS build
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /app/target/release/hotel-erp /usr/local/bin/hotel-erp
# The database (erp.db) and backups/ live in /data, which is a volume.
WORKDIR /data
EXPOSE 3000
CMD ["hotel-erp"]
