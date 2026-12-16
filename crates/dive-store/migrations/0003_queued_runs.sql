create index runs_queued on runs (session_id) where meta->>'status' = 'queued';
