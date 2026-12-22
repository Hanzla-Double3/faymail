SELECT jsonb_build_object(
  'tenant', to_jsonb(t),
  'daily_limit', fay_daily_limit(t.tenant_id),
  'domains', (SELECT coalesce(jsonb_agg(d), '[]') FROM domains d),
  'mailboxes', (SELECT coalesce(jsonb_agg(m), '[]') FROM mailboxes m),
  'aliases', (SELECT coalesce(jsonb_agg(a ORDER BY a.address), '[]') FROM
    (SELECT alias_id,address,mailbox_id,created_at FROM aliases) a),
  'recovery', (SELECT coalesce(jsonb_agg(h),'[]') FROM
    (SELECT mailbox_id,count(*) AS messages,sum(size_bytes) AS bytes FROM mail WHERE state='held' GROUP BY mailbox_id) h),
  'relay', (SELECT jsonb_build_object('provider',provider,'region',region,'configuration_set',configuration_set,'updated_at',updated_at) FROM relay_settings),
  'callbacks', (SELECT coalesce(jsonb_agg(c),'[]') FROM
    (SELECT provider,topic_arn,updated_at FROM callback_settings) c),
  'sends', (SELECT coalesce(jsonb_object_agg(status,n),'{}') FROM (SELECT status,count(*) AS n FROM sends GROUP BY status) s),
  'scheduled', (SELECT coalesce(jsonb_object_agg(key_id,n),'{}') FROM
    (SELECT key_id,count(*) AS n FROM sends WHERE status='queued' AND send_at IS NOT NULL GROUP BY key_id) s),
  'unresolved_sends', (SELECT coalesce(jsonb_agg(u),'[]') FROM
    (SELECT send_id,mailbox_id,recipients,attempts,smtp_code,updated_at FROM sends WHERE status='unknown' ORDER BY updated_at LIMIT 50) u),
  'webhooks', (SELECT coalesce(jsonb_agg(w),'[]') FROM
    (SELECT mailbox_id,url,send_events,updated_at FROM webhook_endpoints) w),
  'subscriptions', (SELECT coalesce(jsonb_agg(p),'[]') FROM
    (SELECT subscription_id,mailbox_id,key_id,split_part(endpoint,'/',3) AS service,updated_at
    FROM push_subscriptions ORDER BY updated_at DESC LIMIT 200) p),
  'notifications', (SELECT coalesce(jsonb_object_agg(status,n),'{}') FROM
    (SELECT status,count(*) AS n FROM notification_jobs GROUP BY status) n),
  'suppressions', (SELECT coalesce(jsonb_agg(x),'[]') FROM
    (SELECT address,reason,created_at FROM suppressions ORDER BY created_at DESC LIMIT 100) x),
  'keys', (SELECT coalesce(jsonb_agg(k),'[]') FROM
    (SELECT key_id,mailbox_id,prefix,scope,push_register,can_send,from_name,created_at,expires_at,last_used_at,revoked_at FROM api_keys WHERE identity_id IS NULL) k),
  'audit', (SELECT coalesce(jsonb_agg(a),'[]') FROM
    (SELECT actor,action,subject,occurred_at FROM audit_events ORDER BY occurred_at DESC LIMIT 50) a)
) FROM tenants t WHERE t.tenant_id=$1
