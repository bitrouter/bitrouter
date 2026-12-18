# The native checks and the multi-platform build use the same runtime index.
# https://github.com/GoogleContainerTools/distroless
FROM gcr.io/distroless/cc-debian13:nonroot@sha256:147226966a55b5d45e282d5c504872f2b0abcc2ef2a3a7eba44f8e175f872bdd
ARG TARGETARCH
COPY --chmod=0755 container-${TARGETARCH}/bitrouter /usr/local/bin/bitrouter
ENV HOME=/home/nonroot
WORKDIR /home/nonroot
EXPOSE 4356
ENTRYPOINT ["/usr/local/bin/bitrouter"]
CMD ["serve"]
