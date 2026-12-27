# The default sandbox. Both the Docker and the Firecracker backend use it.
# A custom image needs /bin/sh, tini, and a user with ID 1000.
FROM debian:13-slim
RUN apt-get update \
  && apt-get install -y --no-install-recommends \
    build-essential ca-certificates curl git iproute2 jq nodejs npm procps python3 python3-pip python3-venv tini \
  && rm -rf /var/lib/apt/lists/* \
  && useradd --create-home --uid 1000 --shell /bin/bash sandbox \
  && mkdir /work && chown sandbox:sandbox /work
ENV HOME=/home/sandbox
USER sandbox
WORKDIR /work
