ARG WORKER_IMAGE
FROM ${WORKER_IMAGE}
USER root
RUN apt-get update && apt-get install -y --no-install-recommends git netcat-openbsd openssh-client && rm -rf /var/lib/apt/lists/*
COPY --chown=root:root config/ /etc/cloudthinker/
COPY --chown=root:root bin/ /opt/cloudthinker/bin/
RUN chmod -R go-w /etc/cloudthinker /opt/cloudthinker/bin
USER 10001
