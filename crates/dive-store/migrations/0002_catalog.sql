create table catalog_revisions (
    tenant text primary key,
    revision bigint not null
);

create table catalog_versions (
    tenant text not null,
    kind text not null,
    name text not null,
    version bigint not null,
    source text not null,
    author text not null,
    visibility text not null,
    created_at bigint not null,
    primary key (tenant, kind, name, version)
);

create table catalog_live (
    tenant text not null,
    kind text not null,
    name text not null,
    version bigint not null,
    primary key (tenant, kind, name),
    foreign key (tenant, kind, name, version) references catalog_versions (tenant, kind, name, version)
);

create table catalog_changes (
    tenant text not null,
    revision bigint not null,
    kind text not null,
    name text not null,
    version bigint,
    changed_by text not null,
    changed_at bigint not null,
    primary key (tenant, revision)
);

create index catalog_changes_name on catalog_changes (tenant, kind, name, revision desc);
