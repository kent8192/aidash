FROM nats:2.12.15-alpine@sha256:e01e9f09c03f60a8ded4785444ec4c5b2fd18a773b8b874daeefeff559119316
USER root
RUN apk add --no-cache python3 openssl && mkdir -p /data /run/aidash/trust /run/aidash/workload /run/aidash/enrolment && chown -R 10001:10001 /data /run/aidash
COPY runner/workload_enrol.py deploy/nats/start.py /opt/aidash/
USER 10001:10001
ENTRYPOINT ["python3", "/opt/aidash/start.py"]
CMD []
