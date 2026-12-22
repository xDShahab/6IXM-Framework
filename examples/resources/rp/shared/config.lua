-- Shared RP configuration: starting profile, jobs and the item catalog.
-- Loaded by both the server and the client runtime of this resource.

RPConfig = {
    job = 'civilian',
    start = { cash = 500, bank = 2500 },

    salary_interval = 120000, -- ms between two paid shifts (rp:work)
    max_weight = 20,          -- total inventory weight a player can carry
    max_item_count = 50,      -- max count of a single item
    max_cash = 100000,
    max_bank = 5000000,
    max_transfer = 10000,     -- max cash in one rp:pay

    jobs = {
        civilian = { label = 'Civilian', salary = 0 },
        taxi     = { label = 'Taxi Driver', salary = 250 },
        mechanic = { label = 'Mechanic', salary = 350 },
        medic    = { label = 'Paramedic', salary = 450 },
        police   = { label = 'Police Officer', salary = 500 },
    },

    items = {
        water     = { label = 'Water', weight = 1, price = 5 },
        bread     = { label = 'Bread', weight = 1, price = 8 },
        donut     = { label = 'Donut', weight = 1, price = 4 },
        phone     = { label = 'Phone', weight = 1, price = 150 },
        medkit    = { label = 'Med Kit', weight = 3, price = 90 },
        repairkit = { label = 'Repair Kit', weight = 4, price = 120 },
    },
}
