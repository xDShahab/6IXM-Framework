RegisterNUICallback('profile', function(data, cb)
    local name = tostring(data.name or '')
    if #name == 0 or #name > 24 then
        cb({ ok = false, error = 'Enter a name of 1–24 characters.' })
        return
    end
    SendNUIMessage({ action = 'profile', name = name })
    cb({ ok = true })
end)
