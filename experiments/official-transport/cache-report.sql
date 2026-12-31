-- Read with sqlite3 -readonly. Only completed B generation requests are eligible.
-- B's SSE rows can include SIWC. The journal doesn't distinguish those accounts.
WITH samples AS (
    SELECT upstream_transport AS transport,
           coalesce(nullif(response_model, ''), model) AS served_model,
           input_tokens, cached_input_tokens,
           CASE WHEN input_tokens > 0 AND cached_input_tokens BETWEEN 0 AND input_tokens
                THEN 1 ELSE 0 END AS reported
      FROM requests
     WHERE action = 'responses' AND status = 'succeeded' AND model_outcome = 'completed'
       AND upstream_transport IN ('ws', 'sse')
       AND json_extract(scheduling, '$.directReason') = '账户使用 B 方案直连上游'
)
SELECT transport, served_model, count(*) AS completed,
       sum(reported) AS measured, count(*) - sum(reported) AS excluded,
       sum(input_tokens) FILTER (WHERE reported) AS input_tokens,
       sum(cached_input_tokens) FILTER (WHERE reported) AS cached_tokens,
       round(100.0 * sum(cached_input_tokens) FILTER (WHERE reported)
             / nullif(sum(input_tokens) FILTER (WHERE reported), 0), 2) AS cached_token_pct,
       round(100.0 * count(*) FILTER (WHERE reported AND cached_input_tokens > 0)
             / nullif(sum(reported), 0), 2) AS requests_with_cache_pct
  FROM samples
 GROUP BY transport, served_model
 ORDER BY transport, served_model;
