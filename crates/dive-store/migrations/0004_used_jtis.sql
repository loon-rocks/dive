create table used_jtis (
    jti text primary key,
    run_id text not null,
    expires_at bigint
);

create index used_jtis_expires_at on used_jtis (expires_at) where expires_at is not null;

insert into used_jtis (jti, run_id, expires_at)
select
    id,
    id,
    case
        when jsonb_typeof(meta->'token_expires_at') = 'number'
             and (meta->>'token_expires_at') ~ '^-?[0-9]+$'
             and (meta->>'token_expires_at')::numeric between -9223372036854775808 and 9223372036854775807
        then (meta->>'token_expires_at')::bigint
        else null
    end
from runs
on conflict (jti) do nothing;

insert into used_jtis (jti, run_id, expires_at)
select
    elem #>> '{}',
    runs.id,
    null
from runs
cross join lateral jsonb_array_elements(
    case
        when jsonb_typeof(runs.meta->'answer_jtis') = 'array' then runs.meta->'answer_jtis'
        else '[]'::jsonb
    end
) as elem
where jsonb_typeof(elem) = 'string'
  and length(elem #>> '{}') > 0
on conflict (jti) do nothing;
