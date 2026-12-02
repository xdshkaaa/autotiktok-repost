FROM debian:bookworm-slim AS browser-runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates chromium chromium-driver fonts-liberation xvfb x11vnc novnc \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --create-home --uid 10001 bot
USER bot
ENV CHROME_BIN=/usr/bin/chromium
EXPOSE 8080

FROM rust:1.93-bookworm AS build
WORKDIR /app
COPY Cargo.toml Cargo.lock selectors.example.json ./
COPY src ./src
RUN cargo build --locked --release

FROM browser-runtime
COPY --from=build /app/target/release/autotiktok-repost /usr/local/bin/
CMD ["/usr/local/bin/autotiktok-repost"]
