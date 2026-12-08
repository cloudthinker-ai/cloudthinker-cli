# syntax=docker/dockerfile:1

FROM debian:bookworm-slim

LABEL org.opencontainers.image.source=https://github.com/cloudthinker-ai/cloudthinker-cli

RUN --mount=type=cache,id=ct-apt-bookworm-cache,target=/var/cache/apt,sharing=locked \
    --mount=type=cache,id=ct-apt-bookworm-lists,target=/var/lib/apt/lists,sharing=locked \
    rm -f /etc/apt/apt.conf.d/docker-clean \
    && printf 'Binary::apt::APT::Keep-Downloaded-Packages "true";\n' > /etc/apt/apt.conf.d/keep-cache \
    && apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends ca-certificates \
    && useradd --uid 10001 --create-home --shell /usr/sbin/nologin cloudthinker

ARG TARGETARCH
COPY --link --chmod=0755 dist/linux-${TARGETARCH}/cloudthinker /usr/local/bin/cloudthinker

USER 10001

ENTRYPOINT ["cloudthinker"]
CMD ["worker", "start"]
