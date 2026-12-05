# Dymini Edge from the static, release-built Linux binary.
FROM alpine:3.22

RUN apk add --no-cache ca-certificates
ARG TARGETARCH
COPY dist/dymini-edge-${TARGETARCH} /usr/local/bin/dymini-edge

USER 10001:10001
EXPOSE 8080 8443
ENTRYPOINT ["/usr/local/bin/dymini-edge"]
CMD ["--config", "/var/lib/dymini-panel/edge/routes.json"]
