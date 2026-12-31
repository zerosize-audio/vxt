-- Runs inside REAPER: one session with the plugin, step by step, the way a user works. It writes the
-- steps to an event file, which daw_test.py reads while it measures the CPU, and records the audio.
-- The job (VXT_DAW_JOB) is a Lua file that returns a table; see daw_test.py.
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

local function wait_for(what, seconds, check)
  local start = r.time_precise()
  while not check() do
    if r.time_precise() - start > seconds then error(what .. " took more than " .. seconds .. " s") end
    coroutine.yield()
  end
  return r.time_precise() - start
end

-- The score. Each slot selects a patch, then plays two short notes and a chord. PROBE holds a run of
-- short notes and HOLD one chord, both without a patch change, for "does it sound" and "is it the
-- same sound as before".
local SLOT, PROBE, HOLD = 5, 300, 500
local score_end = #job.patches * SLOT

local function add_score(track)
  local item = r.CreateNewMIDIItemInProj(track, 0, HOLD + 10)
  local take = r.GetActiveTake(item)
  local function ppq(t) return r.MIDI_GetPPQPosFromProjTime(take, t) end
  local function note(at, length, pitch)
    r.MIDI_InsertNote(take, false, false, ppq(at), ppq(at + length), 0, pitch, 100, true)
  end
  for i, patch in ipairs(job.patches) do
    local t = (i - 1) * SLOT
    r.MIDI_InsertCC(take, false, false, ppq(t), 0xC0, 0, patch, 0)
    note(t + 1, 0.4, 60)
    note(t + 2, 0.4, 60)
    for _, pitch in ipairs({ 48, 60, 67 }) do note(t + 3, 1.5, pitch) end
  end
  for i = 0, 700 do note(PROBE + i * 0.25, 0.2, 60) end
  for _, pitch in ipairs({ 48, 60, 67 }) do note(HOLD + 1, 2, pitch) end
  r.MIDI_Sort(take)
end

local function add_instrument(track)
  local start = r.time_precise()
  local fx = r.TrackFX_AddByName(track, job.fx, false, -1)
  if fx < 0 then error("REAPER does not find " .. job.fx) end
  local _, ident = r.TrackFX_GetNamedConfigParm(track, fx, "fx_ident")
  log("fx_file", ident)
  return r.time_precise() - start
end

-- An instrument track and, after it, a track that is fed by it and records it: REAPER does not play the
-- notes of a track that records.
local function new_track()
  local count = r.CountTracks(0)
  r.InsertTrackAtIndex(count, false)
  r.InsertTrackAtIndex(count + 1, false)
  local track, recorder = r.GetTrack(0, count), r.GetTrack(0, count + 1)
  r.CreateTrackSend(track, recorder)
  r.SetMediaTrackInfo_Value(recorder, "B_MAINSEND", 0)
  r.SetMediaTrackInfo_Value(recorder, "I_RECMODE", 3) -- its output in stereo, latency compensated
  r.SetMediaTrackInfo_Value(recorder, "I_RECMON", 0)
  return track
end

local function instruments() return r.CountTracks(0) // 2 end
local function instrument(i) return r.GetTrack(0, 2 * i) end
local function recorder(i) return r.GetTrack(0, 2 * i + 1) end

local function stop() r.Main_OnCommand(40667, 0) end -- stop, save all recorded media

-- Play the probe until every track sounds; the time that took.
local function until_ready(seconds)
  r.SetEditCurPos(PROBE, false, false)
  r.Main_OnCommand(1007, 0)
  local took = wait_for("the first sound", seconds, function()
    if r.GetPlayPosition() > PROBE + 170 then r.SetEditCurPos(PROBE, false, true) end
    for i = 0, instruments() - 1 do
      if r.Track_GetPeakInfo(instrument(i), 0) < 0.03 then return false end
    end
    return true
  end)
  stop()
  wait(1)
  return took
end

-- Record every instrument, in real time, from project time `from` for `length` seconds.
local function record(name, from, length)
  for i = 0, instruments() - 1 do r.SetMediaTrackInfo_Value(recorder(i), "I_RECARM", 1) end
  local before = r.GetUnderrunTime()
  r.SetEditCurPos(from, false, false)
  log("begin", name)
  r.Main_OnCommand(1013, 0)
  wait_for("the recording", length + 60, function() return r.GetPlayPosition() >= from + length end)
  log("end", name)
  stop()
  if r.GetUnderrunTime() ~= before then log("host_underrun", name) end
  for i = 0, instruments() - 1 do
    local track = recorder(i)
    local item = r.GetTrackMediaItem(track, 0)
    if not item then error("nothing was recorded") end
    local file = r.GetMediaSourceFileName(r.GetMediaItemTake_Source(r.GetActiveTake(item)))
    log("audio", table.concat({ name, i, r.GetMediaItemInfo_Value(item, "D_POSITION"), file }, "|"))
    r.DeleteTrackMediaItem(track, item)
    r.SetMediaTrackInfo_Value(track, "I_RECARM", 0)
  end
end

local function open(path)
  r.Main_openProject("noprompt:" .. path)
  if instruments() ~= 1 or r.TrackFX_GetCount(r.GetTrack(0, 0)) ~= 1 then
    error("the reopened project has lost its track or plugin")
  end
end

-- A copy of the saved project with another render speed: 0 as fast as possible, 1 real time.
local function with_render_speed(path, speed)
  local file = io.open(path, "rb")
  local text = file:read("a")
  file:close()
  local count
  text, count = text:gsub("RENDER_1X %d+", "RENDER_1X " .. speed)
  if count ~= 1 then error("no render speed in the project file") end
  local copy = out .. "render" .. speed .. ".rpp"
  file = io.open(copy, "wb")
  file:write(text)
  file:close()
  return copy
end

-- Export the project at `path`; `at_once` starts while the plugin still loads.
local function render(name, path, at_once)
  open(path)
  if not at_once then until_ready(120) end
  local length = score_end / 2
  for key, value in pairs({
    RENDER_SETTINGS = 0, RENDER_BOUNDSFLAG = 0, RENDER_STARTPOS = 0, RENDER_ENDPOS = length,
    RENDER_SRATE = job.rate, RENDER_CHANNELS = 2, RENDER_TAILFLAG = 0, RENDER_ADDTOPROJ = 0,
  }) do
    r.GetSetProjectInfo(0, key, value, true)
  end
  r.GetSetProjectInfo_String(0, "RENDER_FILE", job.out, true)
  r.GetSetProjectInfo_String(0, "RENDER_PATTERN", name, true)
  r.GetSetProjectInfo_String(0, "RENDER_FORMAT", "ZXZhdxgAAA==", true) -- 24-bit WAV
  local start = r.time_precise()
  r.Main_OnCommand(42230, 0) -- render, close the dialog when done
  log("measure", name .. "_speed|" .. length / (r.time_precise() - start))
  log("audio", table.concat({ name, 0, 0, out .. name .. ".wav" }, "|"))
end

local function session()
  log("reaper", r.GetAppVersion())
  r.GetSetProjectInfo(0, "PROJECT_SRATE", job.rate, true)
  r.GetSetProjectInfo(0, "PROJECT_SRATE_USE", 1, true)
  local track = new_track()
  add_score(track)
  local saved = out .. "session.rpp"
  -- Saving a copy does not give the open project a folder, and REAPER would record to the user's own.
  r.GetSetProjectInfo_String(0, "RECORD_PATH", out .. "Media", true)
  r.Main_SaveProjectEx(0, saved, 0)
  wait(3)
  local _, block = r.GetAudioDeviceInfo("BSIZE")
  local _, rate = r.GetAudioDeviceInfo("SRATE")
  local _, mode = r.GetAudioDeviceInfo("MODE")
  log("device", table.concat({ mode, block, rate }, " "))

  r.SetEditCurPos(PROBE, false, false)
  r.Main_OnCommand(1007, 0)
  log("begin", "without_plugin")
  wait(5)
  log("end", "without_plugin")
  stop()

  log("step", "insert")
  log("measure", "insert_seconds|" .. add_instrument(track))
  log("measure", "first_sound_seconds|" .. until_ready(900))
  wait(5)
  log("begin", "idle")
  wait(8)
  log("end", "idle")

  log("step", "play")
  record("play", 0, score_end)
  if job.speed_only then
    r.Main_SaveProjectEx(0, job.out .. "/speed.rpp", 0)
    open(job.out .. "/speed.rpp") -- as at the end: REAPER then quits without asking to save
    wait(1)
    log("done")
    r.Main_OnCommand(40004, 0)
    return
  end
  record("before_save", HOLD, 4)

  log("step", "save and reopen")
  wait(8)
  r.Main_SaveProjectEx(0, saved, 0)
  open(saved)
  log("measure", "reopen_seconds|" .. until_ready(120))
  record("after_reopen", HOLD, 4)

  log("step", "render")
  render("render_realtime", with_render_speed(saved, 1))
  render("render_fast", with_render_speed(saved, 0))
  render("render_at_once", with_render_speed(saved, 0), true)

  log("step", "four instances")
  open(saved)
  for _ = 2, 4 do
    local extra = new_track()
    add_score(extra)
    add_instrument(extra)
  end
  until_ready(120)
  record("four", 0, 4 * SLOT)

  log("step", "remove and insert again")
  for _ = 1, 3 do
    for i = 0, instruments() - 1 do r.TrackFX_Delete(instrument(i), 0) end
    wait(0.5)
    for i = 0, instruments() - 1 do add_instrument(instrument(i)) end
    wait(0.5)
  end
  until_ready(120)

  if job.editor then
    log("step", "editor")
    open(saved)
    until_ready(120)
    for _ = 1, 3 do
      r.TrackFX_Show(r.GetTrack(0, 0), 0, 3)
      wait(1)
      r.TrackFX_Show(r.GetTrack(0, 0), 0, 2)
      wait(0.5)
    end
    r.TrackFX_Show(r.GetTrack(0, 0), 0, 3)
    wait(2)
    if not r.TrackFX_GetFloatingWindow(r.GetTrack(0, 0), 0) then error("the editor did not open") end
    record("editor", 0, 4 * SLOT)
    r.TrackFX_Show(r.GetTrack(0, 0), 0, 2)
  end

  log("step", "quit")
  open(saved)
  wait(1)
  log("done")
  r.Main_OnCommand(40004, 0)
end

local run = coroutine.create(session)
local function tick()
  local ok, message = coroutine.resume(run)
  if not ok then
    log("error", (message:gsub("^.-session%.lua:", "session.lua:")))
    return
  end
  if coroutine.status(run) ~= "dead" then r.defer(tick) end
end
tick()
