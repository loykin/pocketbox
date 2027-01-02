FROM alpine:3.22
WORKDIR /app
COPY report.awk .
ENTRYPOINT ["awk", "-f", "/app/report.awk"]
