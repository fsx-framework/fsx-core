-- SPDX-License-Identifier: Apache-2.0
-- The job this resource serves. `group` is the key of a [groups.*] table in
-- the core config; nothing here grants anything.
Config = {
    group = 'medic',
    -- Shown to players: "You are not a medic."
    title = 'medic',
    -- The lowest grade that may go on duty through this resource.
    minGrade = 0,
    commands = {
        status = 'medic',
        duty = 'medic_duty',
        count = 'medics',
        -- Make this job the player's primary job. Needs the groups.primary
        -- grant; leave it out to serve duty only.
        primary = 'medic_primary',
    },
}
