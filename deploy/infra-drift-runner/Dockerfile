# syntax=docker/dockerfile:1

ARG WORKER_IMAGE
FROM ${WORKER_IMAGE}
USER root
RUN --mount=type=cache,id=ct-apt-bookworm-cache,target=/var/cache/apt,sharing=locked \
    --mount=type=cache,id=ct-apt-bookworm-lists,target=/var/lib/apt/lists,sharing=locked \
    rm -f /etc/apt/apt.conf.d/docker-clean \
    && printf 'Binary::apt::APT::Keep-Downloaded-Packages "true";\n' > /etc/apt/apt.conf.d/keep-cache \
    && apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends git netcat-openbsd openssh-client
COPY --link --chown=0:0 --chmod=0755 bin/ /opt/cloudthinker/bin/
COPY --link --chown=0:0 config/ /etc/cloudthinker/
RUN chmod -R go-w /etc/cloudthinker
USER 10001
