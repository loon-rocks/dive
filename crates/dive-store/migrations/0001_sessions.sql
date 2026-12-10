create table sessions (
    id text primary key,
    tenant text not null,
    owner text not null,
    kind text not null,
    deployment text not null,
    environment text not null,
    project text,
    active_run text,
    lease_holder text,
    lease_expires_at bigint,
    updated_at bigint not null,
    meta jsonb not null
);

create index sessions_listing on sessions (tenant, updated_at desc, id);
create index sessions_leased on sessions (lease_expires_at) where active_run is not null and lease_holder is not null;

create table runs (
    id text primary key,
    session_id text not null references sessions (id) on delete cascade,
    meta jsonb not null
);

create index runs_session on runs (session_id);

create table entries (
    session_id text not null references sessions (id) on delete cascade,
    seq bigint not null,
    run_id text not null,
    message boolean not null,
    entry jsonb not null,
    primary key (session_id, seq)
);

create index entries_run on entries (run_id);

create table spans (
    session_id text not null references sessions (id) on delete cascade,
    ord bigserial,
    span jsonb not null,
    primary key (session_id, ord)
);

create table tool_shapes (
    tool text primary key,
    schema jsonb not null,
    example jsonb not null,
    seen_count bigint not null
);
