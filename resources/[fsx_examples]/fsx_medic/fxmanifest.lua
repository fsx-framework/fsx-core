-- SPDX-License-Identifier: Apache-2.0
-- Example job resource, using only the public SDK. The job is configured, not coded: define the
-- group in the core config and point config.lua at it. A copy of this
-- resource with another config.lua serves another job.
--   /medic                 your medic grade, primary job and duty
--   /medic_primary         make medic your primary job (you must be a member)
--   /medic_duty <on|off>   go on or off duty (the medic job must be primary)
--   /medics                medics on duty and online
--
-- An operator grants membership (fsx-server groups grant, or a roster
-- resource with groups.manage); only the player makes a job primary.
--
-- Core config (fsx.toml):
--   [groups.medic]
--   label = "Emergency Medical Services"
--   manager_min_grade = 2
--   [groups.medic.grades]
--   "0" = "Trainee"
--   "1" = "Paramedic"
--   "2" = "Supervisor"
--
--   [resources.fsx_medic]
--   requires = ["identity", "groups"]
--   grants = ["profile.read", "groups.read", "groups.duty", "groups.primary",
--             "operation.read", "operation.resolve"]
-- groups.primary is durable, so it needs operation.read and
-- operation.resolve too. Without it, remove `primary` from config.lua.
fx_version 'cerulean'
game 'gta5'
server_only 'yes'
dependency 'fsx_core'
server_script '@fsx_core/server/sdk.lua'
server_script 'config.lua'
server_script 'server.lua'
