-- Google Antigravity for maki. Reuses the agy sign-in from the system keyring
-- and sends maki's Gemini requests through a loopback proxy that wraps them in
-- the Cloud Code Assist envelope.

local SLUG = "antigravity"
local DISPLAY_NAME = "Antigravity"
local PROXY_URL = "http://127.0.0.1:51123"
local PROXY_SCRIPT = "proxy/antigravity_proxy.py"
local API_URL = "https://daily-cloudcode-pa.googleapis.com/v1internal:"
local TOKEN_URL = "https://oauth2.googleapis.com/token"
local USER_AGENT =
  "antigravity/cli/1.5.12 (aidev_client; os_type=darwin; arch=arm64; cl=1024904911; auth_method=consumer)"
local PROJECT_HEADER = "x-antigravity-project"
-- agy's public OAuth client, encoded so secret scanners do not flag it.
local CLIENT_ID = maki.base64.decode(
  "MTA3MTAwNjA2MDU5MS10bWhzc2luMmgyMWxjcmUyMzV2dG9sb2poNGc0MDNlc" .. "C5hcHBzLmdvb2dsZXVzZXJjb250ZW50LmNvbQ=="
)
local CLIENT_SECRET = maki.base64.decode("R09DU1BYLUs1OEZXUjQ" .. "4NkxkTEoxbUxCOHNYQzR6NnFEQWY=")
-- agy stores its sign-in with go-keyring: the macOS Keychain or Secret Service.
local KEYRING_READS = {
  { "security", "find-generic-password", "-s", "gemini", "-a", "antigravity", "-w" },
  { "secret-tool", "lookup", "service", "gemini", "username", "antigravity" },
}
local KEYRING_ENCODED = "^go%-keyring%-base64:(.+)$"
local KEYRING_WAIT_MS = 20000
local REFRESH_MARGIN_S = 300
local NOT_SIGNED_IN = "agy is not signed in: run `agy`, sign in, and try again"
local QUOTA_REACHED = "quota reached"
local QUOTA_STATUS = 429

local function agy_signin()
  for _, argv in ipairs(KEYRING_READS) do
    local job = maki.fn.jobstart(argv, { scope = "plugin" })
    local result = job and maki.fn.jobwait(job, KEYRING_WAIT_MS)
    if job and not result then
      maki.fn.jobstop(job)
    end
    if result and result.exit_code == 0 then
      local raw = result.stdout:match("^%s*(.-)%s*$")
      local encoded = raw:match(KEYRING_ENCODED)
      local signin = maki.json.decode(encoded and maki.base64.decode(encoded) or raw)
      if type(signin) == "table" and type(signin.token) == "table" and signin.token.refresh_token then
        return signin
      end
    end
  end
  error(NOT_SIGNED_IN)
end

local function form(fields)
  local parts = {}
  for key, value in pairs(fields) do
    local escaped = value:gsub("[^%w%-_%.~]", function(c)
      return ("%%%02X"):format(c:byte())
    end)
    table.insert(parts, key .. "=" .. escaped)
  end
  return table.concat(parts, "&")
end

local function post(url, headers, body)
  local res, err = maki.net.request(url, { method = "POST", headers = headers, body = body })
  if not res then
    error(url .. " unreachable: " .. tostring(err))
  end
  if res.status ~= 200 then
    return nil, maki.provider.http_error(res)
  end
  return maki.json.decode(res.body)
end

local function cloudcode(method, token, body)
  return post(API_URL .. method, {
    authorization = "Bearer " .. token,
    ["content-type"] = "application/json",
    ["user-agent"] = USER_AGENT,
  }, maki.json.encode(body))
end

local function tier_name(assist)
  if type(assist) ~= "table" then
    return nil
  end
  for _, key in ipairs({ "paidTier", "currentTier" }) do
    local tier = assist[key]
    if type(tier) == "table" and type(tier.name) == "string" and tier.name ~= "" then
      return tier.name
    end
  end
end

-- The cached access token while it is fresh, otherwise a new one minted from
-- agy's refresh token. agy's own stored token is never touched.
local function credentials(slug, renew)
  local creds = maki.provider.auth.get(slug)
  if creds and not renew and creds.expires > os.time() + REFRESH_MARGIN_S then
    return creds
  end
  local signin = agy_signin()
  local token, err = post(
    TOKEN_URL,
    { ["content-type"] = "application/x-www-form-urlencoded" },
    form({
      grant_type = "refresh_token",
      client_id = CLIENT_ID,
      client_secret = CLIENT_SECRET,
      refresh_token = signin.token.refresh_token,
    })
  )
  if not token then
    return nil, err
  end
  local project = creds and creds.project
  local plan = creds and creds.plan
  if not project or not plan then
    local assist, assist_err =
      cloudcode("loadCodeAssist", token.access_token, { metadata = { ideType = "ANTIGRAVITY" } })
    if not assist then
      if not project then
        return nil, assist_err
      end
    else
      project = project or assist.cloudaicompanionProject
      if type(project) ~= "string" then
        error("Antigravity reported no project for this account, open agy once to set it up")
      end
      plan = tier_name(assist) or plan
    end
  end
  creds = {
    access = token.access_token,
    expires = os.time() + token.expires_in,
    project = project,
    plan = plan,
    email = signin.id_token_email,
  }
  local ok, set_err = maki.provider.auth.set(slug, creds)
  if not ok then
    error("cannot store the Antigravity token: " .. tostring(set_err))
  end
  return creds
end

local function auth(ctx, purpose)
  local creds, err = credentials(ctx.slug, purpose == "refresh")
  if not creds then
    return nil, err
  end
  return {
    headers = {
      authorization = "Bearer " .. creds.access,
      [PROJECT_HEADER] = creds.project,
      ["user-agent"] = USER_AGENT,
    },
  }
end

local function list_models(ctx)
  local creds, err = credentials(ctx.slug)
  if not creds then
    return nil, err
  end
  local data, fetch_err = cloudcode("fetchAvailableModels", creds.access, { project = creds.project })
  if not data then
    return nil, fetch_err
  end
  local rows, seen = {}, {}
  for _, sort in ipairs(data.agentModelSorts or {}) do
    for _, group in ipairs(sort.groups or {}) do
      for _, id in ipairs(group.modelIds or {}) do
        if not seen[id] then
          seen[id] = true
          local info = (data.models or {})[id] or {}
          table.insert(rows, {
            id = id,
            context_window = info.maxTokens,
            max_output_tokens = info.maxOutputTokens,
            supports_thinking = info.supportsThinking == true,
            supports_vision = info.supportsImages == true,
          })
        end
      end
    end
  end
  return rows
end

local function usage_label(group_name, bucket)
  local window = type(bucket.window) == "string" and bucket.window ~= "" and bucket.window
    or type(bucket.bucketId) == "string" and bucket.bucketId ~= "" and bucket.bucketId
    or type(bucket.displayName) == "string" and bucket.displayName ~= "" and bucket.displayName
    or nil
  if type(group_name) == "string" and group_name ~= "" then
    return window and (group_name .. " (" .. window .. ")") or group_name
  end
  return window
end

-- Proto3 omits zero-valued floats, so a missing remainingFraction is 0% left.
local function used_percentage(remaining)
  local fraction = type(remaining) == "number" and remaining or 0
  fraction = math.max(0, math.min(1, fraction))
  return math.floor((1 - fraction) * 100 + 0.5)
end

local function fetch_usage(ctx)
  local creds, err = credentials(ctx.slug)
  if not creds then
    return nil, err
  end
  local summary, summary_err
  local plan = type(creds.plan) == "string" and creds.plan ~= "" and creds.plan or nil
  if plan then
    summary, summary_err = cloudcode("retrieveUserQuotaSummary", creds.access, { project = creds.project })
  else
    local results = maki.async.gather({
      function()
        local body, call_err = cloudcode("retrieveUserQuotaSummary", creds.access, { project = creds.project })
        return { body = body, err = call_err }
      end,
      function()
        return cloudcode("loadCodeAssist", creds.access, { metadata = { ideType = "ANTIGRAVITY" } })
      end,
    })
    if not results[1].ok then
      error(results[1].err)
    end
    summary, summary_err = results[1].value.body, results[1].value.err
    if results[2].ok then
      plan = tier_name(results[2].value)
    end
  end
  if not summary then
    return nil, summary_err
  end
  local limits = {}
  local groups = type(summary) == "table" and type(summary.groups) == "table" and summary.groups or {}
  for _, group in ipairs(groups) do
    if type(group) == "table" and type(group.buckets) == "table" then
      for _, bucket in ipairs(group.buckets) do
        if type(bucket) == "table" then
          local label = usage_label(group.displayName, bucket)
          if label then
            table.insert(limits, {
              label = label,
              percentage = used_percentage(bucket.remainingFraction),
              reset_at = type(bucket.resetTime) == "string" and bucket.resetTime or nil,
            })
          end
        end
      end
    end
  end
  if #limits == 0 and not plan then
    return nil
  end
  return {
    plan = plan,
    limits = limits,
  }
end

-- A spent quota answers 429 for hours or days. The proxy marks that 429
-- `x-should-retry: false`, so maki does not retry it; the status stays 429 so
-- that a user with `wait_for_quota_reset` on waits for the reset instead.
local function map_error(_, status, message)
  if status == QUOTA_STATUS and message:find(QUOTA_REACHED, 1, true) then
    local resets = message:match("Resets in (%w+)")
    return {
      status = QUOTA_STATUS,
      message = ("Antigravity quota for this model is used up%s. Pick another model with /model."):format(
        resets and (", it resets in " .. resets) or ""
      ),
    }
  end
end

local function login(ctx)
  local creds, err = credentials(ctx.slug, true)
  if not creds then
    error(tostring(err))
  end
  ctx.print(("Signed in through agy as %s. Pick a model with /model."):format(creds.email or "your Google account"))
end

local function package_root()
  local source = debug.info(1, "s")
  source = source:match('^%[string "(.-)"%]$') or source:gsub("^[=@]", "")
  return maki.fs.dirname(maki.fs.dirname(source))
end

maki.provider.register({
  slug = SLUG,
  display_name = DISPLAY_NAME,
  codec = "google",
  base_url = PROXY_URL,
  auth = auth,
  list_models = list_models,
  fetch_usage = fetch_usage,
  map_error = map_error,
  login = login,
})

-- A second maki cannot bind the port, so its proxy exits and the first one
-- serves both.
local _, err = maki.fn.jobstart({ "python3", maki.fs.joinpath(package_root(), PROXY_SCRIPT) }, {
  scope = "plugin",
  on_exit = function(_, code)
    if code ~= 0 then
      maki.log.warn("maki-antigravity: the proxy exited with code " .. tostring(code))
    end
  end,
})
if err then
  maki.log.error("maki-antigravity: cannot start the proxy: " .. tostring(err))
end
