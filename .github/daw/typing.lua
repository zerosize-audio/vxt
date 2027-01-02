-- Runs inside REAPER for typing_test.py, which presses the keys: one track with the plugin and its
-- editor open. Writes its state to events.txt ten times a second and does what the file "ask" says.
local r = reaper
local job = dofile(os.getenv("VXT_DAW_JOB"))
local out = job.out .. "/"
local events = io.open(out .. "events.txt", "a")

local function log(name, value)
  events:write(name, "\t", tostring(value or ""), "\n")
  events:flush()
end

local function wait(seconds)
  local stop = r.time_precise() + seconds
  while r.time_precise() < stop do coroutine.yield() end
end

local function playing() return r.GetPlayState() & 1 end

local function session()
  log("reaper", r.GetAppVersion())
  r.InsertTrackAtIndex(0, false)
  local track = r.GetTrack(0, 0)
  local item = r.CreateNewMIDIItemInProj(track, 0, 1000)
  local take = r.GetActiveTake(item)
  for i = 0, 3900 do
    local from = r.MIDI_GetPPQPosFromProjTime(take, i * 0.25)
    r.MIDI_InsertNote(take, false, false, from, r.MIDI_GetPPQPosFromProjTime(take, i * 0.25 + 0.2), 0, 60, 100, true)
  end
  r.MIDI_Sort(take)
  local found
  for _ = 1, 30 do
    for _, name in ipairs({ job.fx, "VXT Emulator (Zerosize Audio)", "VXT Emulator" }) do
      if not found and r.TrackFX_AddByName(track, name, false, -1) >= 0 then found = name end
    end
    if found then break end
    wait(1)
  end
  if not found then error("REAPER does not find " .. job.fx) end
  log("plugin", found)
  local output
  for i = 0, r.TrackFX_GetNumParams(track, 0) - 1 do
    local _, name = r.TrackFX_GetParamName(track, 0, i, "")
    if name == "Output" then output = i end
  end
  if not output then error("no Output parameter") end

  wait(3) -- REAPER is still starting when it runs this
  local start, told = r.time_precise(), 0
  while r.Track_GetPeakInfo(track, 0) < 0.03 do
    local waited = r.time_precise() - start
    if waited > 600 then error("no sound after 600 s") end
    if playing() == 0 then r.Main_OnCommand(1007, 0) end
    if waited > told then
      log("waiting", playing() .. " at " .. r.GetPlayPosition() .. ", peak " .. r.Track_GetPeakInfo(track, 0))
      told = told + 30
    end
    coroutine.yield()
  end
  log("sound", r.time_precise() - start)
  r.Main_OnCommand(1016, 0)
  wait(5)
  r.TrackFX_Show(track, 0, 3)
  wait(5)
  log("ready")

  while true do
    local _, shown = r.TrackFX_GetFormattedParamValue(track, 0, output, "")
    log("state", playing() .. "|" .. shown)
    local ask = io.open(out .. "ask", "r")
    if ask then
      local what = ask:read("a")
      ask:close()
      os.remove(out .. "ask")
      if what == "stop" then
        r.Main_OnCommand(1016, 0)
      elseif what == "close" then
        r.TrackFX_Show(track, 0, 2)
      elseif what == "open" then
        r.TrackFX_Show(track, 0, 3)
      elseif what == "peak" then
        log("peak", r.Track_GetPeakInfo(track, 0))
      elseif what == "quit" then
        r.TrackFX_Delete(track, 0)
        wait(1)
        log("done")
        return
      else
        local _, chunk = r.GetTrackStateChunk(track, "", false)
        local file = io.open(out .. what, "wb")
        file:write(chunk)
        file:close()
      end
      log("did", what)
    end
    wait(0.1)
  end
end

local run = coroutine.create(session)
local function tick()
  local ok, message = coroutine.resume(run)
  if not ok then
    log("error", message)
    return
  end
  if coroutine.status(run) ~= "dead" then r.defer(tick) end
end
tick()
