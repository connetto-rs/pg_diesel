# Stops a PostgreSQL server once no client connected to it for a whole period.
# Arguments: the period in seconds, the postmaster's process id, psql, the
# server's port and the key of the advisory lock leases take while they connect.
exec </dev/null >/dev/null 2>&1
seen=
while sleep "$1" && kill -0 "$2"; do
    seen=$(
        PGCONNECT_TIMEOUT=10 "$3" --no-psqlrc --quiet --no-align --tuples-only \
            --host=127.0.0.1 --port="$4" --username=postgres --dbname=postgres \
            --set=ON_ERROR_STOP=1 --set=lock="$5" --set=seen="$seen" <<'SQL'
SELECT pg_try_advisory_lock(:lock) AS locked \gset
\if :locked
-- The counters a session reads include itself only once flushed.
SELECT pg_stat_force_next_flush() \g /dev/null
SELECT string_agg(datid || ':' || sessions, ' ' ORDER BY datid) AS sessions,
       coalesce(string_agg(datid || ':' || (sessions - (datname = current_database())::integer), ' ' ORDER BY datid) = :'seen', false)
       AND NOT EXISTS (SELECT FROM pg_stat_activity
                       WHERE pid <> pg_backend_pid() AND backend_type IN ('client backend', 'walsender')) AS idle,
       split_part(pg_read_file('postmaster.pid'), E'\n', 1) AS postmaster
FROM pg_stat_database WHERE datname IS NOT NULL \gset
\if :idle
\setenv POSTMASTER :postmaster
\! kill -INT "$POSTMASTER"
-- Holds the lock until the shutdown ends this session.
SELECT pg_sleep(60) \g /dev/null
\endif
\echo :sessions
\endif
SQL
    ) || seen=
done
