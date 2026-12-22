-- Basic RP systems: profile, job, money and inventory for every player.
--
-- The server is authoritative: profile changes are written to the player's
-- statebag (job, cash, bank, inventory) and replicated to every client.
-- Start vice-server with `--protect-state job,cash,bank,inventory` so clients
-- cannot overwrite these keys themselves.
--
-- Client events: rp:setJob, rp:work, rp:pay, rp:buy, rp:use, rp:dropItem.
-- Exports for other resources: GetProfile, SetJob, AddMoney, GiveItem,
-- RemoveItem, SaveAll (call as exports.rp:GiveItem(id, item, count)).

local RESOURCE = GetCurrentResourceName()
local DATA_FILE = 'data/profiles.txt'
local USABLE = { water = true, bread = true, donut = true, medkit = true }

local cfg = RPConfig
local sessions = {} -- player id -> profile
local profiles = {} -- profile key -> profile (persisted)

local function to_int(v)
    if type(v) ~= 'number' then return nil end
    return math.tointeger(v)
end

local function names_of(t)
    local names = {}
    for k in pairs(t) do names[#names + 1] = k end
    table.sort(names)
    return names
end

local function sanitize_name(name)
    local n = tostring(name or ''):gsub('%c', ''):sub(1, 24)
    if n == '' then n = 'player' end
    return n
end

local function profile_key(name)
    return (name:lower():gsub('[^%w_%-]', '_'))
end

local function inventory_weight(inv)
    local total = 0
    for item, count in pairs(inv) do
        local def = cfg.items[item]
        if def then total = total + def.weight * count end
    end
    return total
end

local function notify(id, kind, text)
    TriggerClientEvent('rp:notify', id, { kind = kind, text = text })
end

local function push(id, p)
    local st = Player(id).state
    st.job = p.job
    st.cash = p.cash
    st.bank = p.bank
    st.inventory = p.inventory
end

local function write_state(p, key)
    local id = p.id
    if not id or not sessions[id] then return end
    if key == 'inventory' then
        Player(id).state.inventory = p.inventory
    else
        Player(id).state[key] = p[key]
    end
end

-- Persistence: one tab-separated line per profile in data/profiles.txt.
local function serialize(p)
    local parts = {}
    for _, item in ipairs(names_of(p.inventory)) do
        parts[#parts + 1] = ('%s=%d'):format(item, p.inventory[item])
    end
    return ('%s\t%s\t%s\t%d\t%d\t%s'):format(p.key, p.name, p.job, p.cash, p.bank, table.concat(parts, ','))
end

local function save_profiles()
    local lines = {}
    for _, key in ipairs(names_of(profiles)) do
        lines[#lines + 1] = serialize(profiles[key])
    end
    table.sort(lines)
    return SaveResourceFile(RESOURCE, DATA_FILE, table.concat(lines, '\n'))
end

local function load_profiles()
    local raw = LoadResourceFile(RESOURCE, DATA_FILE)
    if not raw then return end
    for line in raw:gmatch('[^\r\n]+') do
        local key, name, job, cash, bank, inv =
            line:match('^([^\t]+)\t([^\t]+)\t([^\t]+)\t(%-?%d+)\t(%-?%d+)\t?(.*)$')
        if key and cfg.jobs[job] then
            local inventory = {}
            for item, n in (inv or ''):gmatch('([%w_]+)=(%d+)') do
                if cfg.items[item] then inventory[item] = math.tointeger(tonumber(n)) or 0 end
            end
            profiles[key] = {
                key = key,
                name = name,
                job = job,
                cash = math.min(cfg.max_cash, math.max(0, math.tointeger(tonumber(cash)) or 0)),
                bank = math.min(cfg.max_bank, math.max(0, math.tointeger(tonumber(bank)) or 0)),
                inventory = inventory,
            }
        end
    end
end

local function set_job(id, job)
    local p = sessions[id]
    if not p or type(job) ~= 'string' or not cfg.jobs[job] then return false end
    if p.job ~= job then
        p.job = job
        write_state(p, 'job')
    end
    return true
end

local function change_money(id, account, delta)
    local p = sessions[id]
    local d = to_int(delta)
    if not p or not d then return nil end
    if account == 'cash' then
        p.cash = math.max(0, math.min(cfg.max_cash, p.cash + d))
        write_state(p, 'cash')
        return p.cash
    elseif account == 'bank' then
        p.bank = math.max(0, math.min(cfg.max_bank, p.bank + d))
        write_state(p, 'bank')
        return p.bank
    end
    return nil
end

local function give_item(id, item, count)
    local p = sessions[id]
    local n = to_int(count) or 1
    if not p or type(item) ~= 'string' or not cfg.items[item] or n < 1 then return false end
    local have = p.inventory[item] or 0
    if have + n > cfg.max_item_count then return false end
    if inventory_weight(p.inventory) + cfg.items[item].weight * n > cfg.max_weight then return false end
    p.inventory[item] = have + n
    write_state(p, 'inventory')
    return true
end

local function remove_item(id, item, count)
    local p = sessions[id]
    local n = to_int(count) or 1
    if not p or type(item) ~= 'string' or n < 1 then return false end
    local have = p.inventory[item] or 0
    if have < n then return false end
    if have == n then p.inventory[item] = nil else p.inventory[item] = have - n end
    write_state(p, 'inventory')
    return true
end

-- Exports so other resources (jobs, shops, admin tools) can drive the profile.
exports('GetProfile', function(id)
    local p = sessions[to_int(id) or -1]
    if not p then return nil end
    return { name = p.name, job = p.job, cash = p.cash, bank = p.bank, inventory = p.inventory }
end)
exports('SetJob', function(id, job) return set_job(to_int(id) or -1, job) end)
exports('AddMoney', function(id, account, delta) return change_money(to_int(id) or -1, account, delta) end)
exports('GiveItem', function(id, item, count) return give_item(to_int(id) or -1, item, count) end)
exports('RemoveItem', function(id, item, count) return remove_item(to_int(id) or -1, item, count) end)
exports('SaveAll', function() return save_profiles() end)

load_profiles()

SetInterval(60000, function() save_profiles() end)

AddEventHandler('playerJoining', function(name)
    local id = source
    name = sanitize_name(name)
    local key = profile_key(name)
    local p = profiles[key]
    if not p then
        p = { key = key, name = name, job = cfg.job, cash = cfg.start.cash, bank = cfg.start.bank, inventory = {} }
        profiles[key] = p
    end
    p.name = name
    p.id = id
    p.last_shift = nil
    sessions[id] = p
    push(id, p)
    local label = cfg.jobs[p.job] and cfg.jobs[p.job].label or p.job
    notify(id, 'info', ('Welcome %s! Job: %s, cash $%d, bank $%d'):format(name, label, p.cash, p.bank))
    print(('%s (#%d) joined with profile %s'):format(name, id, key))
end)

AddEventHandler('playerDropped', function(reason)
    local id = source
    local p = sessions[id]
    if not p then return end
    p.id = nil
    sessions[id] = nil
    save_profiles()
    print(('%s (#%d) left (%s), profile saved'):format(p.name, id, tostring(reason)))
end)

AddEventHandler('onResourceStop', function(name)
    if name == RESOURCE then save_profiles() end
end)

RegisterNetEvent('rp:setJob', function(job)
    local id = source
    local p = sessions[id]
    if not p then return end
    if type(job) ~= 'string' or not cfg.jobs[job] then
        notify(id, 'error', 'Unknown job. Available: ' .. table.concat(names_of(cfg.jobs), ', '))
        return
    end
    if p.job == job then
        notify(id, 'warn', 'You already work as ' .. cfg.jobs[job].label)
        return
    end
    set_job(id, job)
    notify(id, 'success', ('New job: %s'):format(cfg.jobs[job].label))
end)

RegisterNetEvent('rp:work', function()
    local id = source
    local p = sessions[id]
    if not p then return end
    local def = cfg.jobs[p.job]
    if not def then return end
    if def.salary <= 0 then
        notify(id, 'warn', 'Civilians have no salary: pick a job first')
        return
    end
    local now = GetGameTimer()
    if p.last_shift and now - p.last_shift < cfg.salary_interval then
        local left = math.ceil((cfg.salary_interval - (now - p.last_shift)) / 1000)
        notify(id, 'warn', ('Shift not finished, try again in %ds'):format(left))
        return
    end
    p.last_shift = now
    change_money(id, 'bank', def.salary)
    notify(id, 'success', ('%s shift done: +$%d (bank $%d)'):format(def.label, def.salary, p.bank))
end)

RegisterNetEvent('rp:pay', function(target, amount)
    local id = source
    local p = sessions[id]
    local to = to_int(target)
    local other = to and sessions[to]
    if not p or not other or to == id then
        notify(id, 'error', 'Player is not online')
        return
    end
    local amt = to_int(amount)
    if not amt or amt < 1 or amt > cfg.max_transfer then
        notify(id, 'error', ('Amount must be 1..%d'):format(cfg.max_transfer))
        return
    end
    if p.cash < amt then
        notify(id, 'error', 'Not enough cash')
        return
    end
    p.cash = p.cash - amt
    other.cash = math.min(cfg.max_cash, other.cash + amt)
    write_state(p, 'cash')
    write_state(other, 'cash')
    notify(id, 'success', ('Paid $%d to %s'):format(amt, other.name))
    notify(to, 'info', ('%s paid you $%d'):format(p.name, amt))
end)

RegisterNetEvent('rp:buy', function(item, count)
    local id = source
    local p = sessions[id]
    local def = type(item) == 'string' and cfg.items[item] or nil
    if not p or not def then
        notify(id, 'error', 'Unknown item. Available: ' .. table.concat(names_of(cfg.items), ', '))
        return
    end
    local n = count == nil and 1 or to_int(count)
    if not n or n < 1 or n > 50 then
        notify(id, 'error', 'Count must be 1..50')
        return
    end
    if (p.inventory[item] or 0) + n > cfg.max_item_count then
        notify(id, 'error', ('Cannot carry more than %d of one item'):format(cfg.max_item_count))
        return
    end
    if inventory_weight(p.inventory) + def.weight * n > cfg.max_weight then
        notify(id, 'error', ('Too heavy (max %d)'):format(cfg.max_weight))
        return
    end
    local cost = def.price * n
    if p.bank + p.cash < cost then
        notify(id, 'error', ('Not enough money: $%d needed'):format(cost))
        return
    end
    local from_bank = math.min(p.bank, cost)
    local from_cash = cost - from_bank
    if from_bank > 0 then
        p.bank = p.bank - from_bank
        write_state(p, 'bank')
    end
    if from_cash > 0 then
        p.cash = p.cash - from_cash
        write_state(p, 'cash')
    end
    p.inventory[item] = (p.inventory[item] or 0) + n
    write_state(p, 'inventory')
    notify(id, 'success', ('Bought %dx %s for $%d (bank $%d, cash $%d)'):format(n, def.label, cost, p.bank, p.cash))
end)

RegisterNetEvent('rp:use', function(item)
    local id = source
    local p = sessions[id]
    if not p or type(item) ~= 'string' then return end
    if not USABLE[item] or not cfg.items[item] then
        notify(id, 'error', 'You cannot use that item')
        return
    end
    if not remove_item(id, item, 1) then
        notify(id, 'error', 'You do not have that item')
        return
    end
    notify(id, 'info', ('Used %s'):format(cfg.items[item].label))
end)

RegisterNetEvent('rp:dropItem', function(item, count)
    local id = source
    local p = sessions[id]
    if not p or type(item) ~= 'string' or not cfg.items[item] then return end
    local n = count == nil and 1 or to_int(count)
    if not n or n < 1 then
        notify(id, 'error', 'Bad count')
        return
    end
    if not remove_item(id, item, n) then
        notify(id, 'error', 'You do not have that many')
        return
    end
    notify(id, 'info', ('Dropped %dx %s'):format(n, cfg.items[item].label))
end)
