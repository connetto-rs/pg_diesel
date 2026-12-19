FROM postgis/postgis:18-3.7@sha256:7ef5be7f9886f2e5d47862ab9beb1f69e773e72d0148efaf77354784ed532142

LABEL org.opencontainers.image.source=https://github.com/connetto-rs/pg_diesel

RUN apt-get update \
 && apt-get install --yes --no-install-recommends postgresql-18-pgvector=1.0.0-1.pgdg13+1 \
 && rm --recursive --force /var/lib/apt/lists/* /docker-entrypoint-initdb.d/10_postgis.sh
