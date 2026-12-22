-- Client side of the RP demo: shows notifications and profile state changes
-- (job, cash, bank, inventory) in the 6M log / overlay. Game actions
-- elsewhere in your client scripts call TriggerServerEvent('rp:work'), etc.

RegisterNetEvent('rp:notify', function(msg)
    if type(msg) ~= 'table' then return end
    print(('[rp] %s: %s'):format(tostring(msg.kind), tostring(msg.text)))
end)

local function describe_inventory(inv)
    if type(inv) ~= 'table' then return 'empty' end
    local names = {}
    for k in pairs(inv) do names[#names + 1] = k end
    table.sort(names)
    local parts = {}
    for _, k in ipairs(names) do parts[#parts + 1] = ('%s x%s'):format(k, tostring(inv[k])) end
    if #parts == 0 then return 'empty' end
    return table.concat(parts, ', ')
end

AddStateBagChangeHandler(nil, nil, function(bag, key, value)
    if bag ~= ('player:%d'):format(PlayerId()) then return end
    if key == 'job' or key == 'cash' or key == 'bank' then
        print(('[rp] %s = %s'):format(key, tostring(value)))
    elseif key == 'inventory' then
        print(('[rp] inventory = %s'):format(describe_inventory(value)))
    end
end)

AddEventHandler('onClientResourceStart', function(name)
    if name ~= GetCurrentResourceName() then return end
    CreateThread(function()
        Wait(500)
        local st = LocalPlayer.state
        print(('[rp] ready: job=%s cash=%s bank=%s inventory=%s'):format(
            tostring(st.job), tostring(st.cash), tostring(st.bank), describe_inventory(st.inventory)))
    end)
end)
