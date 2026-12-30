# jq -Rn -f deploy/mcp-traffic.jq traffic.log
# Keep one counter per fixed label, never output request metadata or raw lines.
def counter: {requests: 0, bytes: 0};
def sample($r): .requests += 1 | .bytes += $r.size;
def natural: type == "number" and . >= 0 and . <= 9007199254740991 and . == floor;
def pct($n; $d): if $d > 0 then ($n * 10000 / $d | round) / 100 else null end;

reduce inputs as $line (
  {invalid_lines: 0, unknown_method: 0, other_method: 0,
   post: counter, not_modified: 0, rate_limited: 0,
   success_body: counter, unencoded: counter, unknown_encoding: counter,
   by_accept: {}};
  (try ($line | fromjson) catch null) as $r |
  if ($r | type) != "object" or ($r.pm_route | type) != "string" then .invalid_lines += 1
  elif $r.pm_route != "mcp" then .
  elif $r.pm_method == "other" then .other_method += 1
  elif $r.pm_method != "POST" then .unknown_method += 1
  elif ($r.size | natural | not) or ($r.status | natural | not)
       or $r.status < 100 or $r.status > 599 then .invalid_lines += 1
  else
    .post |= sample($r) |
    if $r.status == 304 then .not_modified += 1
    elif $r.status == 429 then .rate_limited += 1
    elif $r.status < 200 or $r.status >= 300 or $r.size == 0 then .
    else
      ($r.pm_accept | if IN("gzip","identity","empty","other") then . else "unknown" end) as $accept |
      .success_body |= sample($r) |
      .by_accept[$accept] //= {success_body: counter, unencoded: counter} |
      .by_accept[$accept].success_body |= sample($r) |
      if $r.pm_encoding == "" or $r.pm_encoding == "identity" then
        .unencoded |= sample($r) |
        .by_accept[$accept].unencoded |= sample($r)
      elif ($r.pm_encoding | IN("br","gzip","zstd","deflate") | not) then
        .unknown_encoding |= sample($r)
      else . end
    end
  end
)
| .unencoded_request_pct = pct(.unencoded.requests; .success_body.requests)
| .unencoded_byte_pct = pct(.unencoded.bytes; .success_body.bytes)
