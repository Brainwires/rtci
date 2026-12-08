# The signaling server (it serves the browser page too). The native peer is not in the image.
FROM rust:1-slim AS build
WORKDIR /src
COPY . .
RUN cargo build --release --bin signal

FROM debian:stable-slim
RUN useradd --system --no-create-home app
COPY --from=build /src/target/release/signal /usr/local/bin/signal
USER app
ENV LISTEN=0.0.0.0:8080
EXPOSE 8080
CMD ["signal"]
