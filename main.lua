-- YaJarvis Lua-плагин: VKpyMusic
-- Поиск музыки и получение треков из ВКонтакте.
--
-- Контракт: kind="lua", api=1. Все HTTP-запросы через jarvis.fetch
-- (разрешены домены api.vk.com и oauth.vk.com, см. network_allow в plugin.json).
--
-- Авторизация воспроизводит flow библиотеки vkpymusic (TokenReceiver):
--   * GET https://oauth.vk.com/token с grant_type=password (VkMobileClient);
--   * при need_validation -> auth.validatePhone (запрос СМС) -> повтор с кодом;
--   * need_captcha через браузер на колонке не решается (см. README).
-- Полученный токен сохраняется в jarvis.store и переживает обновления.

local CLIENT_ID = "2274003"       -- VkMobileClient
local CLIENT_SECRET = "hHbZxrka2uZ6jB1inYsH"
local VK_API_VERSION = "5.131"

-- ---------- HTTP helpers ----------

local function http_get(url, timeout_ms)
  local ok_req, res = pcall(jarvis.fetch, url, { timeout_ms = timeout_ms or 15000 })
  if not ok_req then
    return nil, "Ошибка сети: " .. tostring(res)
  end
  if not res.ok then
    return nil, "HTTP " .. tostring(res.status)
  end
  local ok_json, data = pcall(jarvis.json.decode, res.body)
  if not ok_json or type(data) ~= "table" then
    return nil, "Некорректный JSON в ответе"
  end
  return data, nil
end

local function build_query(params)
  local q = {}
  for k, v in pairs(params or {}) do
    table.insert(q, k .. "=" .. jarvis.urlencode(tostring(v)))
  end
  return table.concat(q, "&")
end

-- ---------- State / settings ----------

local function cfg()
  return jarvis.settings or {}
end

local function cfg_login()  return cfg().login  or "" end
local function cfg_password() return cfg().password or "" end
local function cfg_token()  return cfg().token  or "" end

local STORE_KEY = "vk_token"

-- Получает сохранённый токен из jarvis.store (если не задан готовый в настройках).
local function get_saved_token()
  local ok, val = pcall(function() return jarvis.store.get(STORE_KEY) end)
  if ok and type(val) == "string" and val ~= "" then return val end
  return nil
end

local function set_saved_token(token)
  if type(token) == "string" and token ~= "" then
    pcall(function() jarvis.store.set(STORE_KEY, token) end)
  end
end

-- Приоритет: готовый токен из настроек -> сохранённый в хранилище.
local function effective_token()
  local t = cfg_token()
  if t ~= "" then return t end
  return get_saved_token()
end

local function has_credentials()
  return cfg_login() ~= "" and cfg_password() ~= ""
end

local function update_auth_status()
  if effective_token() then
    jarvis.status("VKpyMusic: токен сохранён, не проверен")
  elseif has_credentials() then
    jarvis.status("VKpyMusic: логин и пароль заданы, вход не выполнен")
  else
    jarvis.status("VKpyMusic: настройте вход")
  end
end

-- ---------- VK API (с токеном) ----------

local function vk_request(method, params, timeout_ms)
  local token = effective_token()
  if not token then
    return nil, "Нет токена. Укажите логин и пароль в настройках (или готовый токен) и проверьте токен командой «проверь вк токен»."
  end

  local q = { "https=1", "lang=ru", "extended=1", "v=" .. VK_API_VERSION }
  for k, v in pairs(params or {}) do
    table.insert(q, k .. "=" .. jarvis.urlencode(tostring(v)))
  end
  table.insert(q, "access_token=" .. jarvis.urlencode(token))

  local data, err = http_get(
    "https://api.vk.com/method/" .. method .. "?" .. table.concat(q, "&"),
    timeout_ms
  )
  if err then return nil, err end
  if data.error then
    local code = tostring(data.error.error_code or data.error.code or "?")
    return nil, "VK ошибка " .. code .. ": " .. tostring(data.error.error_msg or "неизвестно")
  end
  jarvis.status("VKpyMusic: авторизация подтверждена")
  return data.response, nil
end

-- ---------- Авторизация (oauth) ----------

local function auth_request(code, captcha)
  local params = {
    grant_type = "password",
    client_id = CLIENT_ID,
    client_secret = CLIENT_SECRET,
    username = cfg_login(),
    password = cfg_password(),
    scope = "audio,offline",
    ["2fa_supported"] = 1,
    force_sms = 1,
    v = VK_API_VERSION,
  }
  if code and code ~= "" then params.code = code end
  if captcha and captcha ~= "" then params.success_token = captcha end

  return http_get("https://oauth.vk.com/token?" .. build_query(params), 10000)
end

local function request_sms(sid)
  local params = { sid = tostring(sid), v = VK_API_VERSION }
  local data, err = http_get(
    "https://api.vk.com/method/auth.validatePhone?" .. build_query(params),
    5000
  )
  if err then return nil, err end
  if data.error then
    return nil, "VK не смог отправить SMS-код: " .. tostring(data.error.error_msg or "неизвестно")
  end
  return data, nil
end

-- Возвращает (token, nil) или (nil, err).
local function obtain_token()
  if not has_credentials() then
    return nil, "Не заданы логин и пароль в настройках плагина."
  end

  local data, err = auth_request(nil, nil)
  if err then return nil, err end
  if data.access_token and data.access_token ~= "" then
    return data.access_token, nil
  end
  -- Код уже отправлен (2FA): в поле code в ответе VK присылает валидацию.
  if data.validation_sid and data.validation_sid ~= "" then
    local _, sms_err = request_sms(data.validation_sid)
    if sms_err then return nil, sms_err end
    return nil, "SMS_SENT"
  end
  local errmsg = data.error or "неизвестно"
  return nil, "VK авторизация не удалась: " .. tostring(errmsg)
end

-- Отправляет СМС-код на телефон (для flow 2FA). Возвращает (token, nil) или (nil, err).
local function submit_code(code)
  local data, err = auth_request(code, nil)
  if err then
    jarvis.status("VKpyMusic: ошибка авторизации")
    return nil, err
  end
  if data.access_token and data.access_token ~= "" then
    return data.access_token, nil
  end
  jarvis.status("VKpyMusic: ошибка авторизации")
  return nil, "Неверный код или авторизация не удалась: " .. tostring(data.error or "неизвестно")
end

-- ---------- Форматирование ----------

local function take(list, n)
  local out = {}
  for i = 1, math.min(n, #list) do out[i] = list[i] end
  return out
end

local function format_songs(items, limit)
  local t = {}
  for i, s in ipairs(take(items, limit or 5)) do
    local dur = tonumber(s.duration) or 0
    local min = math.floor(dur / 60)
    local sec = dur % 60
    table.insert(t, (i) .. ". " .. (s.artist or "") .. " - " .. (s.title or "")
      .. " (" .. min .. ":" .. string.format("%02d", sec) .. ")")
  end
  if #t == 0 then return "Ничего не найдено." end
  return table.concat(t, "; ")
end

-- ---------- Инструменты ----------

local function tool_search_music(args)
  local query = type(args) == "table" and tostring(args.query or "") or ""
  if query == "" then return "Укажите название песни или исполнителя." end
  local count = tonumber(args.count) or 5
  if count < 1 or count > 20 then count = 5 end

  local data, err = vk_request("audio.search", {
    q = query, count = count, offset = 0, sort = 0, autocomplete = 1,
  })
  if err then return err end
  local items = data and data.items
  if type(items) ~= "table" or #items == 0 then
    return "По запросу «" .. query .. "» ничего не найдено."
  end
  return format_songs(items, count)
end

local function tool_user_music(args)
  local uid = type(args) == "table" and tostring(args.user_id or "") or ""
  if uid == "" or not tostring(uid):match("^%-?%d+$") then
    return "Укажите числовой id пользователя (без имени, например 123456789)."
  end
  local count = tonumber(args.count) or 5
  if count < 1 or count > 20 then count = 5 end

  local data, err = vk_request("audio.get", { owner_id = uid, count = count, offset = 0 })
  if err then return err end
  local items = data and data.items
  if type(items) ~= "table" or #items == 0 then
    return "У пользователя " .. uid .. " нет открытой музыки."
  end
  return format_songs(items, count)
end

local function tool_music_links(args)
  local query = type(args) == "table" and tostring(args.query or "") or ""
  if query == "" then return "Укажите название песни или исполнителя." end

  local data, err = vk_request("audio.search", {
    q = query, count = 3, offset = 0, sort = 0, autocomplete = 1,
  })
  if err then return err end
  local items = data and data.items
  if type(items) ~= "table" or #items == 0 then return "Ничего не найдено." end

  local t = {}
  for _, s in ipairs(take(items, 3)) do
    local url = s.url and tostring(s.url) or ""
    if url ~= "" and url:match("^https?://") then
      table.insert(t, (s.artist or "") .. " - " .. (s.title or "") .. ": " .. url)
    else
      table.insert(t, "Нет ссылки для " .. (s.artist or "") .. " - " .. (s.title or ""))
    end
  end
  return table.concat(t, "; ")
end

-- Универсальный вход: если токена нет, пытается авторизоваться по логину/паролю.
local function ensure_auth()
  if effective_token() then return "Токен уже есть.", nil end
  if not has_credentials() then
    update_auth_status()
    return nil, "Нет токена. Укажите логин и пароль в настройках плагина."
  end
  local token, err = obtain_token()
  if err == "SMS_SENT" then
    jarvis.status("VKpyMusic: ожидается SMS-код")
    return nil, "Вам отправлен СМС-код. Введите его командой «вк код <число>»."
  end
  if err then
    jarvis.status("VKpyMusic: ошибка авторизации")
    return nil, err
  end
  set_saved_token(token)
  jarvis.status("VKpyMusic: токен получен, проверяю")
  return "Токен получен и сохранён.", nil
end

local function tool_check_token()
  if not effective_token() then
    local msg, err = ensure_auth()
    if err then return err end
    if msg then jarvis.log("VKpyMusic: " .. msg) end
  end
  local data, err = vk_request("account.getProfileInfo", {}, 8000)
  if err then
    jarvis.status("VKpyMusic: токен не подтверждён")
    return err
  end
  local name = data and (data.first_name or "") .. " " .. (data.last_name or "")
  if name and name:match("%S") then
    return "Токен действителен. Профиль: " .. name .. "."
  end
  return "Токен действителен."
end

-- ---------- Возвращаемая таблица ----------

return {
  init = function()
    update_auth_status()
  end,

  configure = function()
    tool_check_token()
  end,

  -- Быстрые голосовые команды. Возвращаем nil на чужие фразы.
  command = function(text)
    if text == "проверь вк токен" or text == "статус вк музыки" then
      return tool_check_token()
    end
    -- «вк код <число>» — ввод СМС-кода для 2FA
    local code = text:match("^вк код (%d+)$")
    if code then
      local token, err = submit_code(code)
      if err then return err end
      set_saved_token(token)
      return tool_check_token()
    end
    return nil
  end,

  tools = {
    {
      name = "vk_search_music",
      description = "Ищет музыку в ВКонтакте по названию песни или исполнителю и возвращает короткий список найденных треков.",
      parameters = {
        type = "object",
        properties = {
          query = { type = "string", description = "Название песни или исполнитель" },
          count = { type = "number", description = "Сколько треков вернуть (1-20, по умолчанию 5)" },
        },
        required = { "query" },
      },
      handler = tool_search_music,
    },
    {
      name = "vk_user_music",
      description = "Возвращает список открытых аудиозаписей пользователя ВКонтакте по его числовому id.",
      parameters = {
        type = "object",
        properties = {
          user_id = { type = "string", description = "Числовой id пользователя, например 123456789" },
          count = { type = "number", description = "Сколько треков вернуть (1-20, по умолчанию 5)" },
        },
        required = { "user_id" },
      },
      handler = tool_user_music,
    },
    {
      name = "vk_music_links",
      description = "Возвращает прямые mp3-ссылки на первые найденные в ВКонтакте треки по запросу.",
      parameters = {
        type = "object",
        properties = {
          query = { type = "string", description = "Название песни или исполнитель" },
        },
        required = { "query" },
      },
      handler = tool_music_links,
    },
    {
      name = "vk_check_token",
      description = "Проверяет действительность VK токена (автоматически входит по логину и паролю из настроек, если нужно) и возвращает имя профиля.",
      parameters = {
        type = "object",
        properties = {},
        required = {},
      },
      handler = tool_check_token,
    },
    {
      name = "vk_submit_code",
      description = "Вводит СМС-код подтверждения входа ВКонтакте (если после логина и пароля запрошен двухфакторный код).",
      parameters = {
        type = "object",
        properties = {
          code = { type = "string", description = "Цифровой код из СМС" },
        },
        required = { "code" },
      },
      handler = function(args)
        local code = type(args) == "table" and tostring(args.code or "") or ""
        if code == "" or not code:match("^%d+$") then
          return "Укажите цифровой код из СМС."
        end
        local token, err = submit_code(code)
        if err then return err end
        set_saved_token(token)
        return tool_check_token()
      end,
    },
  },
}