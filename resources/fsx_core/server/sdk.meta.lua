-- SPDX-License-Identifier: Apache-2.0
---@meta
-- LuaLS annotations for the FSX server SDK. Editor support only:
-- point your workspace's `Lua.workspace.library` at this file. Never load it
-- in a manifest; `@fsx_core/server/sdk.lua` is the runtime.

---@alias FSXRetry 'fix'|'never'|'refresh'|'backoff'|'resolve'|'operator'

---@alias FSXErrorCode
---| 'INVALID_ARGUMENT' # Fix the input before sending.
---| 'NOT_YIELDABLE'    # Pass a callback or call from a coroutine.
---| 'UNSUPPORTED'      # The method, event or module is not available.
---| 'FORBIDDEN'        # This resource lacks the grant, or the caller is unknown.
---| 'ID_CONFLICT'      # The operation ID was used with different input.
---| 'NO_JOB'           # The ready actor has no primary job.
---| 'POLICY_DENIED'    # The actor is outside the stash's group policy.
---| 'NOT_READY'        # Not in the right state: choose, load or register first.
---| 'STALE_SESSION'    # The handle is no longer current: reacquire it.
---| 'STALE_VIEW'       # The view revision moved: reread it.
---| 'STALE_CURSOR'     # The cursor belongs to another query.
---| 'OVERLOADED'       # Too much in flight: back off and retry.
---| 'UNAVAILABLE'      # The core or link is unavailable: back off and retry.
---| 'DEADLINE_EXCEEDED' # Not started in time: nothing was executed.
---| 'OUTCOME_UNKNOWN'  # It may have run: settle with FSX.operation.resolve.
---| 'NO_RECEIPT'       # No receipt for an unseen ID in the open era.
---| 'HISTORY_UNAVAILABLE' # A closed or unknown era: never reissue blindly.
---| 'INTEGRITY_FAILURE' # Operator attention needed.
---| 'INCOMPATIBLE'     # Operator attention needed.

---@alias FSXReason 'SLOT_TAKEN'|'POLICY_DENIED'|'STATE_CHANGED'|'LIMIT_EXCEEDED'|'RECIPIENT_UNAVAILABLE'|'INSUFFICIENT_FUNDS'|'OFFER_CHANGED'|'OUT_OF_STOCK'|'NO_CAPACITY'|'CONTAINER_CLOSED'|'BUDGET_EXCEEDED'|'CANCELLED'

---@class FSXError
---@field code FSXErrorCode
---@field message string Safe for logs; never shown to other players.
---@field retry FSXRetry What the caller may do next.

--- An opaque handle for one player session at one generation. A stale
--- handle never resolves to a different player.
---@class FSXHandle
---@field sessionId string
---@field generation integer

---@alias FSXAccount FSXHandle A selecting-account handle (choosing a character).
---@alias FSXActor FSXHandle A ready character handle.

---@class FSXCharacter
---@field characterId string
---@field slot integer 1 up to the slots of the account
---@field displayName string

---@class FSXReceipt
---@field operationId string
---@field sequence string Durable sequence as a decimal string.
---@field status 'committed'|'declined'|'cancelled'
---@field reason? FSXReason For declined and cancelled receipts.
---@field result? table The typed result of a committed operation.

---@class FSXPage
---@field items FSXReceipt[] Newest first.
---@field nextCursor? string Pass back for the next page.

---@class FSXProfile
---@field characterId string
---@field displayName string
---@field firstName? string
---@field lastName? string
---@field birthDate? string
---@field gender? 'male'|'female'|'nonbinary'
---@field nationality? string
---@field heightCm? integer
---@field numbers table<string, string>
---@field playtimeSeconds integer
---@field lastPlayedAt? string Unix milliseconds as a decimal string.

---@class FSXSession
---@field position? FSXPosition Placement in metres with heading in degrees.
---@field bucket? integer
---@field health? integer
---@field armour? integer
---@field dead boolean
---@field lastStand boolean
---@field updatedAt? string Unix milliseconds as a decimal string.

--- The primary group and its session duty (`groups.read`).
---@class FSXJob
---@field groupId string
---@field label string
---@field grade integer 0 to 255
---@field gradeLabel string
---@field duty boolean
---@field isBoss boolean The grade may manage the group.

--- The `primaries` field (`groups.read`, with `[groups.types]`): the primary
--- group ID of each type; `job` is the job's.
---@alias FSXPrimaries table<string, string> By type, e.g. `{ job = 'police', gang = 'ballas' }`.

--- Bag occupancy (`inventory.read`). Item details need inventory.list.
---@class FSXBagSummary
---@field slotsUsed integer
---@field slotLimit integer
---@field mass integer Grams.
---@field massLimit integer Grams.

--- The default view copy: the profile, the job when present and granted,
--- and the view revision. Requires `profile.read`.
---@class FSXView
---@field profile FSXProfile
---@field job? FSXJob
---@field revision string Decimal view revision.

--- One membership in the `groups` field (`groups.read`), ordered by group ID.
---@class FSXMembership
---@field groupId string
---@field grade integer 0 to 255

--- One status in the `status` field (`status.read`), in thousandths of a
--- point: the value stored at `asOf`. While `active`, the value at a later
--- time t (ms) is `value - decayPerHour * (t - asOf) / 3600000`, clamped to
--- 0 and `max`. Decay alone never changes the field or sends a notice.
---@class FSXStatus
---@field value integer Thousandths at `asOf`.
---@field max integer Thousandths.
---@field decayPerHour integer Thousandths per hour while active.
---@field asOf string Unix milliseconds as a decimal string.
---@field active boolean Decay runs: the character is selected.
---@alias FSXStatuses table<string, FSXStatus> By status ID.
--- The `accounts` field (`money.read`, with `[economy.accounts]`): each
--- account kind's balance in minor units as a signed decimal string.
---@alias FSXAccounts table<string, string> By account kind, e.g. `{ bank = '800', cash = '200' }`.
--- One licence of the `licenses` field (`licenses.read`):
--- stored values only, so time alone never changes it. Whether it holds at
--- a moment follows from them: a suspension ends at `suspendedUntil`, the
--- licence at `expiresAt`.
---@class FSXLicense
---@field label string
---@field status 'active'|'suspended'|'revoked'
---@field issuedAt string Unix milliseconds as a decimal string.
---@field expiresAt string? Unix milliseconds; nil never expires.
---@field suspendedUntil string? Unix milliseconds while suspended.
---@field version string Decimal; one step per change.
---@alias FSXLicenses table<string, FSXLicense> By licence ID.
---@alias FSXField 'profile'|'session'|'job'|'groups'|'balance'|'accounts'|'inventory'|'status'|'primaries'|'licenses'

--- One field read in executor order, with the view revision it belongs to.
---@class FSXFresh
---@field value FSXProfile|FSXSession|FSXJob|FSXMembership[]|FSXBagSummary|FSXStatuses|FSXAccounts|FSXPrimaries|string The field's value; a balance is minor units as a decimal string.
---@field rev string Decimal view revision.

---@class FSXProfileInput
---@field firstName string
---@field lastName string
---@field birthDate string YYYY-MM-DD
---@field gender 'male'|'female'|'nonbinary'
---@field nationality? string
---@field heightCm? integer 120 to 220

---@class FSXCreateInput
---@field slot integer 1 up to the slots of the account
---@field displayName? string 1-48 characters, trimmed, no control characters
---@field profile? FSXProfileInput

---@class FSXAssignInput
---@field targetId string The target character.
---@field groupId string
---@field grade integer 0 to 255
---@field expectedGrade integer|'absent' The target's grade as last seen.

---@class FSXRemoveInput
---@field targetId string
---@field groupId string
---@field expectedGrade integer

---@class FSXSetPrimaryInput
---@field groupId string One of the actor's own memberships.

---@class FSXDuty
---@field duty boolean
---@field rev string The view revision after the change.

---@class FSXTransferInput
---@field toCharacterId string
---@field amount string Minor units as a canonical decimal string.
---@field reason 'gift' The reference reason; others need a reviewed policy.
---@field kind? string A transferable account kind; default the default kind.

--- Money between two account kinds of the actor (deposit and withdraw).
---@class FSXMoneyMoveInput
---@field from string An account kind, e.g. 'bank'.
---@field to string Another account kind, e.g. 'cash'.
---@field amount string Minor units as a canonical decimal string.

--- Credits from issuance under the calling resource's budget.
---@class FSXPayInput
---@field characterId? string Default: the actor.
---@field kind string
---@field amount string Minor units as a canonical decimal string.
---@field reason string 1-48 characters of a-z 0-9 . _ -

--- A debit, credited to a group account or to the sink.
---@class FSXChargeInput
---@field characterId? string Default: the actor.
---@field kind string
---@field amount string Minor units as a canonical decimal string.
---@field reason string 1-48 characters of a-z 0-9 . _ -
---@field toGroup? string A group with `account = true`.

--- Money between the actor's default kind and a group account.
---@class FSXGroupMoveInput
---@field groupId string
---@field direction 'deposit'|'withdraw'
---@field amount string Minor units as a canonical decimal string.

--- One ledger entry of the actor (`money.history`).
---@class FSXLedgerEntry
---@field ledgerId string
---@field kind string The actor's account kind.
---@field amount string Signed minor units: a debit is negative.
---@field counterpartyKind string What was on the other side, e.g. 'character'.
---@field reason string
---@field at string Unix milliseconds as a decimal string.

---@class FSXHistoryPage
---@field items FSXLedgerEntry[] Newest first.
---@field nextCursor? string Pass back for the next page.

---@class FSXGroupBalance
---@field groupId string
---@field balance string Minor units as a decimal string.
---@field currency string

---@class FSXInvoiceInput
---@field toCharacterId string
---@field amount string Minor units as a canonical decimal string.
---@field reason string 1-48 characters of a-z 0-9 . _ -
---@field fromGroup? string Send for a group account the actor may invoice for.

---@class FSXInvoiceRef
---@field invoiceId string

---@alias FSXInvoiceStatus 'open'|'paid'|'cancelled'

---@class FSXInvoice
---@field invoiceId string
---@field fromCharacterId string
---@field toCharacterId string
---@field amount string Minor units as a decimal string.
---@field currency string
---@field reason string
---@field status FSXInvoiceStatus
---@field createdAt string Unix milliseconds as a decimal string.
---@field fromGroup? string
---@field closedAt? string Unix milliseconds, once paid or cancelled.

---@class FSXInvoicePage
---@field items FSXInvoice[]
---@field nextCursor? string Pass back for the next page.

---@class FSXMoveInput
---@field fromSlot integer
---@field toSlot integer
---@field itemId string
---@field quantity integer
---@field expectedVersion string|integer The bag version as last listed.
---@field instanceId? string Names a unique stack.

---@class FSXUseInput
---@field slot integer The bag slot holding the item.
---@field itemId string
---@field expectedVersion string|integer The bag version as last listed.
---@field instanceId? string Names a unique stack.
--- A committed use's result: `{ itemId, consumed, slot, version, status }`,
--- `status` each changed status's new value in thousandths by ID.
---@class FSXAdjustInput
---@field statusId string
---@field delta integer|string Nonzero thousandths, signed, at most the status's full range.
---@field reason string 1-48 characters of a-z 0-9 . _ -
---@class FSXStack
---@field slot integer
---@field itemId string
---@field label string
---@field quantity integer
---@field instanceId? string A unique stack's instance.
---@field metadata? table A unique stack's metadata object.

---@class FSXBagPage
---@field version string The bag version these stacks belong to.
---@field items FSXStack[] In slot order.
---@field nextCursor? string Pass back for the next page.

--- A container as the wire names it, relative to the actor: its own bag,
--- a stash this resource may open (shared, or the actor's own per-character
--- stash), a drop, or the trunk or glovebox of a vehicle the actor owns or
--- holds a key to. No reference names another character's bag or stash.
---@class FSXContainerRef
---@field kind 'bag'|'stash'|'drop'|'vehicle'
---@field id? string The stash ID, `drop_` and 16 lowercase hex digits, or the vehicle ID; none for the bag.
---@field part? 'trunk'|'glovebox' For a vehicle only.

--- One page of a container (`inventory.list`).
---@class FSXContainerPage: FSXBagPage
---@field kind 'bag'|'stash'|'drop'|'vehicle'
---@field label? string The configured label of a stash.
---@field slotLimit integer
---@field massLimitG integer
---@field closed boolean A closed drop is an empty page.

--- A position in metres, rounded to the centimetre, each within 20000.
---@class FSXPosition
---@field x number
---@field y number
---@field z number

--- One stack between two containers. At least one side is the actor's
--- bag, unless both are the same stash, drop or vehicle part.
---@class FSXContainerTransferInput
---@field from FSXContainerRef
---@field fromSlot integer
---@field to FSXContainerRef
---@field toSlot integer
---@field itemId string
---@field quantity integer
---@field fromVersion string|integer The source version as last listed; '0' for a per-character stash not created yet.
---@field toVersion string|integer The destination version as last listed.
---@field instanceId? string Names a unique stack.

--- A new drop from the actor's bag, where its server-side entity stands.
---@class FSXDropInput
---@field fromSlot integer
---@field itemId string
---@field quantity integer
---@field expectedVersion string|integer The bag version as last listed.
---@field position FSXPosition Finite numbers of metres; anything else is INVALID_ARGUMENT before sending.
---@field bucket integer The routing bucket, 0 to 2147483647.
---@field instanceId? string Names a unique stack.

--- Items from the actor's bag to another character in a live session.
---@class FSXGiveInput
---@field toCharacterId string
---@field fromSlot integer
---@field itemId string
---@field quantity integer
---@field expectedVersion string|integer The bag version as last listed.
---@field instanceId? string Names a unique stack.

--- One open drop (`inventory.drops`).
---@class FSXDrop
---@field id string
---@field position FSXPosition
---@field bucket integer
---@field version string
---@field usedSlots integer
---@field massG integer
---@field expiresAt? integer Unix seconds; absent or nil when it never expires.

---@class FSXDropPage
---@field items FSXDrop[] Ordered by drop ID.
---@field nextCursor? string Pass back for the next page.

--- `[items.<id>.weapon]`.
---@class FSXWeaponDef
---@field hash string `WEAPON_...`
---@field throwable boolean
---@field ammoItem? string The fungible ammunition item.

--- `[items.<id>.use]`.
---@class FSXUseDef
---@field consume integer
---@field status table<string, integer> Status changes in thousandths by ID.
---@field handler? string The resource the inventory screen asks to perform the use.

---@class FSXItemDef
---@field id string
---@field label string
---@field massG integer
---@field stackLimit integer
---@field unique? true Every unit is an instance with instanceId and metadata.
---@field weapon? FSXWeaponDef
---@field use? FSXUseDef

---@class FSXStashDef
---@field id string
---@field label string
---@field slotLimit integer
---@field massLimitG integer
---@field owner 'shared'|'character'
---@field group? string The group policy: its group, minimum grade and duty.
---@field minGrade? integer
---@field onDuty? boolean
---@field position? FSXPosition The published position, for reach checks.
---@field radius number The published reach in metres.

---@class FSXDropSettings
---@field slotLimit integer
---@field massLimitG integer
---@field lifetimeMinutes integer 0: never expires.
---@field clearOnRestart boolean

--- Every item and stash definition and the drop settings, from one
--- configuration (`inventory.catalog`).
---@class FSXCatalog
---@field configDigest string
---@field drops? FSXDropSettings nil without `[inventory.drops]`.
---@field items FSXItemDef[]
---@field stashes FSXStashDef[]

--- A changed stash, drop or vehicle part in an `inventory.container` notice.
---@class FSXContainerKey
---@field kind 'stash'|'drop'|'vehicle'
---@field id string
---@field characterId? string The owner of a per-character stash.
---@field part? 'trunk'|'glovebox' A vehicle's part.

---@class FSXOffer
---@field id string
---@field version integer
---@field itemId string
---@field unitPrice string Minor units as a canonical decimal string.
---@field currency string
---@field maxQuantity integer

---@class FSXPurchaseInput
---@field offerId string
---@field offerVersion integer The version the player confirmed.
---@field quantity integer

---@alias FSXEvent 'player.loaded'|'player.resynced'|'player.changed'|'player.closed'|'core.availability'|'observer.reset'|'inventory.container'|'vehicle.changed'|'character.data'|'world.data'|'money.payroll'|'invoice.changed'|'license.changed'|'character.created'|'character.deleted'|'server.shutdown'

--- One payroll payment (`money.payroll`, money.read), from the core's
--- payroll timer: the character's primary grade salary, or its off-duty
--- share, into the default kind.
---@class FSXPayrollNotice
---@field characterId string
---@field groupId string
---@field grade integer 0 to 255
---@field amount string Minor units as a decimal string.
---@field onDuty boolean
---@field intervalStart string Unix milliseconds as a decimal string.
---@field ledgerId string

--- An invoice created, paid or cancelled (`invoice.changed`, money.read).
--- An invoice call's notices reach the handlers before its callback.
---@class FSXInvoiceNotice
---@field invoiceId string
---@field status FSXInvoiceStatus
---@field fromCharacterId string
---@field toCharacterId string
---@field fromGroup? string

---@alias FSXCounterpartyKind 'character'|'self'|'group'|'merchant'|'issuance'|'sink'|'account'

--- One posting to a character, group or joint account wallet after commit
--- (`money.changed`, money.read): exactly one of characterId, groupId and
--- accountId. A money call's notices reach the handlers before its callback.
---@class FSXMoneyChangedNotice
---@field ledgerId string
---@field kind string The account kind.
---@field delta string Signed minor units as a decimal string.
---@field balance string Signed minor units after this posting.
---@field reason string
---@field counterpartyKind FSXCounterpartyKind
---@field actorId? string The character whose operation it was.
---@field characterId? string
---@field groupId? string
---@field accountId? string

--- Payloads: player.loaded has source, actor, revision and isNew (the
--- character's first selection ever); player.resynced has actor and rev after
--- a view repair; player.changed has actor, rev and the granted changed
--- fields, at most once per applied revision; player.closed has source, actor
--- and reason; core.availability has ready and reason; observer.reset is
--- empty. inventory.container (inventory.read, and for a stash the resource's
--- `stashes` list) has container, version and closed, and for a drop that
--- just opened position and bucket. vehicle.changed (vehicle.read) has
--- vehicleId, version, stored, owner, ownerKind and plate, minGrade for a
--- group owner and deregistered only as true. character.data has characterId,
--- namespace, key and version, never the value; world.data the same without
--- characterId. money.payroll (FSXPayrollNotice), invoice.changed
--- (FSXInvoiceNotice) and money.changed (FSXMoneyChangedNotice) reach
--- resources holding money.read. license.changed (licenses.read) has
--- characterId, licenseId, status and version; character.created has
--- characterId and slot and character.deleted characterId and hidden (both
--- character.select or character.events). None authorizes a write.
---@class FSXEventPayload
---@field source? integer
---@field actor? FSXHandle
---@field revision? string
---@field rev? string Decimal view revision (player.changed, player.resynced).
---@field fields? FSXField[] Changed fields this resource may read (player.changed).
---@field reason? string (player.closed, core.availability, money.changed)
---@field ready? boolean
---@field container? FSXContainerKey The changed stash, drop or vehicle part (inventory.container).
---@field version? string Its version after the change (inventory.container, vehicle.changed, character.data).
---@field closed? boolean Whether it is closed now (inventory.container).
---@field position? FSXPosition Where a drop that just opened lies (inventory.container).
---@field bucket? integer Its routing bucket (inventory.container).
---@field vehicleId? string The changed vehicle (vehicle.changed).
---@field stored? string Where it is now: `garage:<id>`, `impound` or `out` (vehicle.changed).
---@field owner? string Its owner's character or group ID (vehicle.changed).
---@field ownerKind? 'character'|'group' (vehicle.changed)
---@field plate? string (vehicle.changed)
---@field minGrade? integer A group owner's minimum grade (vehicle.changed).
---@field deregistered? true Only for a deregistered vehicle (vehicle.changed).
---@field kind? string Account kind (money.changed).
---@field delta? string Signed minor units (money.changed).
---@field balance? string Signed minor units after the posting (money.changed).
---@field counterpartyKind? FSXCounterpartyKind (money.changed)
---@field actorId? string The character whose operation it was (money.changed).
---@field accountId? string A joint account (money.changed).
---@field characterId? string Character whose data changed (`character.data`), the paid character (money.payroll) or the wallet's (money.changed).
---@field namespace? string Data namespace (`character.data`, `world.data`).
---@field key? string Data key (`character.data`, `world.data`).
---@field groupId? string (money.payroll, money.changed)
---@field grade? integer (money.payroll)
---@field amount? string Minor units (money.payroll).
---@field onDuty? boolean (money.payroll)
---@field intervalStart? string Unix milliseconds (money.payroll).
---@field ledgerId? string (money.payroll, money.changed)
---@field invoiceId? string (invoice.changed)
---@field status? FSXInvoiceStatus (invoice.changed)
---@field fromCharacterId? string (invoice.changed; absent for a resource's invoice)
---@field fromResource? string (invoice.changed)
---@field fromLabel? string (invoice.changed)
---@field toCharacterId? string (invoice.changed)
---@field fromGroup? string (invoice.changed)
---@field isNew? boolean The character's first selection ever (player.loaded).
---@field licenseId? string (license.changed)
---@field slot? integer (character.created)
---@field hidden? boolean Hidden for good, not soft-deleted (character.deleted).

--- Narrows player events to one actor; player.changed also to fields,
--- which must be granted. money.changed with an actor hears only postings
--- whose characterId or actorId is that actor's character, until the
--- handle goes stale. Other events take no filter.
---@class FSXEventFilter
---@field actor? FSXHandle
---@field fields? FSXField[]

--- One argument of a command. `integer` takes min and max; `word` one word
--- of at most maxLength bytes (default 64); `text` the rest of the line
--- (default 128 bytes), only last; `choice` one of the lowercase values;
--- `player` an online player as an FSXPlayerEntry, named by `me`, a server
--- ID or a public number of any kind (numbers need profile.lookup).
--- `item` a catalog item ID (inventory.read, checked when the command runs);
--- `weapon` a catalog weapon item or a base-game weapon name (`pistol`,
--- `weapon_pistol`) as FSXWeaponArg; `coords` a vector3 from `x y z`,
--- `x,y,z`, `me` (the caller's ped) or `waypoint` (the caller's map waypoint,
--- asked of the client SDK of this resource).
---@class FSXArgSpec
---@field name string Also the key of the converted value in ctx.args.
---@field type 'integer'|'word'|'text'|'choice'|'player'|'item'|'weapon'|'coords'
---@field self? boolean For player: false refuses the caller themselves (default true).
---@field min? integer
---@field max? integer
---@field maxLength? integer Bytes.
---@field values? string[] For choice.
---@field optional? boolean Only after every required argument.

--- Command policy and argument rules. Without `args` the command takes no
--- arguments. Without `ace` every ready player may run it: the command
--- itself authorizes nothing, and the core still checks every call.
---@class FSXCommandOptions
---@field args? FSXArgSpec[]
---@field ace? true|string Require this ACE object (`true`: `command.<name>`), checked with IsPlayerAceAllowed.
---@field selecting? boolean Run for a player choosing a character: ctx.account instead of ctx.actor.
---@field console? boolean Also accept the server console: ctx.console, no actor; replies print to the console.
---@field usage? string Shown when the words do not fit `args`.
---@field aliases? string[] At most 8 more names for the same command.

---@class FSXWeaponArg
---@field name string 'WEAPON_PISTOL'
---@field itemId? string The catalog item, when the word named one.

--- One SDK command for help menus.
---@class FSXCommandInfo
---@field name string
---@field resource string
---@field usage string
---@field ace string?
---@field params { name: string, help: string }[]
---@field aliases string[]

--- Bucket options: lockdown and population apply to the bucket.
---@class FSXBucketOptions
---@field lockdown? 'strict'|'relaxed'|'inactive'
---@field population? boolean
---@field save? boolean false: do not save session.bucket (FSX.buckets.set only).

---@alias FSXCronSpec string|{ at: string }|{ every: number }

---@class FSXCommandContext
---@field name string
---@field source integer The player's source when the command ran; 0 for the console.
---@field console? boolean True when the server console ran it (only with `console`).
---@field actor? FSXActor The ready actor (absent with `selecting`).
---@field account? FSXAccount The selecting account (only with `selecting`).
---@field args table Converted values in order, also keyed by spec name.
---@field reply fun(text: string): boolean?, FSXError? Plain text to this player while the handle is current; otherwise nil and STALE_SESSION.

--- An online ready player: advisory, valid at the moment of the call.
---@class FSXPlayerEntry
---@field source integer
---@field actor FSXActor

--- A public number reference: without `kind`, any kind.
---@class FSXNumberRef
---@field kind? string
---@field value string

--- A group filter for FSX.players (groups.read).
---@class FSXPlayersFilter
---@field group string
---@field minGrade? integer 0-255, default 0.
---@field onDuty? boolean Only those on duty with the group as primary job.

---@class FSXApi
FSX = {}

---@class FSXCharacterApi
FSX.character = {}

---@class FSXOperationApi
FSX.operation = {}

---@class FSXGroupsApi
FSX.groups = {}

---@class FSXMoneyApi
FSX.money = {}

---@class FSXInvoiceApi
FSX.invoice = {}

---@class FSXInventoryApi
FSX.inventory = {}

---@class FSXBucketsApi
FSX.buckets = {}

---@class FSXCommandsApi
FSX.commands = {}

---@class FSXShopApi
FSX.shop = {}
---@class FSXStatusApi
FSX.status = {}
---@class FSXDataApi
FSX.data = {}
---@class FSXSessionApi
FSX.session = {}
---@class FSXModerationApi
FSX.moderation = {}
---@class FSXVehiclesApi
FSX.vehicles = {}
---@class FSXLicensesApi
FSX.licenses = {}
---@class FSXAccountsApi
FSX.accounts = {}
---@class FSXStashApi
FSX.stash = {}

--- A selecting-account handle for a player, or nil. Local. Needs
--- `character.select`: nil for any other resource.
---@param source integer
---@return FSXAccount?
function FSX.account(source) end

--- A ready character handle for a player, or nil. Local.
---@param source integer
---@return FSXActor?
function FSX.actor(source) end

--- The bound player's redacted account reference: `acct_` and 32 hex digits,
--- stable for the account in this world, never its license. nil for a player
--- not bound to the core. Local; no grant.
---@param source integer
---@return string?
function FSX.accountRef(source) end

--- The account's character slots (1-16) as of this player's bind, or nil for
--- a player not bound. Local; no grant. A change applies from the next
--- connection.
--- The second value is true when the number was set for this account alone.
---@param source integer
---@return integer? slots
---@return boolean own
function FSX.accountSlots(source) end

--- A copied field, or the default view, of a ready player. Local. Each
--- field needs its read grant; NOT_READY while the view is repaired;
--- NO_JOB for a job when there is no primary group.
---@param actorOrSource FSXActor|integer
---@param field? FSXField|'revision'
---@return FSXProfile|FSXSession|FSXJob|FSXMembership[]|FSXBagSummary|FSXStatuses|FSXAccounts|FSXView|string|nil value
---@return FSXError? err
function FSX.player(actorOrSource, field) end

--- The ready player `ref` names, or nil when none is online. Local and
--- advisory. A server ID needs no grant; `{ characterId }` and a public
--- number need profile.lookup. INVALID_ARGUMENT for a malformed ref, or a
--- value held under several kinds without `kind`.
---@param ref integer|{ characterId: string }|FSXNumberRef
---@return FSXPlayerEntry? entry
---@return FSXError? err
function FSX.find(ref) end

--- Ready players ordered by server ID: all, or a group's members
--- (groups.read). Local and advisory.
---@param filter? FSXPlayersFilter
---@return FSXPlayerEntry[]? players
---@return FSXError? err
function FSX.players(filter) end

--- A point in metres: a vector3 or `{ x, y, z }`.
---@alias FSXCoords vector3|{ x: number, y: number, z: number }|number[]

--- One player near a point.
---@class FSXNearPlayer
---@field source integer
---@field distance number Metres.
---@field actor? FSXActor Only for a ready player.

--- Joined players whose ped is within `radius` metres of `coords`, in
--- routing bucket `bucket` when given, closest first. Local, from the
--- server's ped positions under OneSync; no grant.
---@param coords FSXCoords
---@param radius number Above 0, at most 100000
---@param bucket? integer
---@return FSXNearPlayer[]? players
---@return FSXError? err
function FSX.playersNear(coords, radius, bucket) end

--- Show plain text to the player of a current handle through the configured
--- presentation resource (ConVar `fsx_presentation`, default `fsx_text`,
--- client event `<name>:text`). Local. STALE_SESSION once the handle is not
--- current; UNAVAILABLE while the presentation resource is not started.
---@param handle FSXHandle
---@param text string UTF-8; control characters become spaces; cut at 240 bytes.
---@return boolean? sent
---@return FSXError? err
function FSX.notify(handle, text) end

--- Register a player command. Requires a ready actor (or with `selecting` a
--- choosing account), checks `ace`, validates the words, then runs the
--- handler in a coroutine of this resource. The console is refused unless
--- `console` is set. Returns an idempotent dispose function.
---@param name string 1-32 lowercase letters, digits or underscores
---@param handler fun(ctx: FSXCommandContext)
---@param options? FSXCommandOptions
---@return fun()? dispose
---@return FSXError? err
function FSX.command(name, handler, options) end

-- RPC, locale and the client SDK. FSX.rpc.register, FSX.rpc.ask and the
-- server FSX.locale are in `@fsx_core/server/sdk.lua`; FSX.rpc.call,
-- FSX.rpc.handle, FSX.client and the client FSX.locale in
-- `@fsx_core/client/sdk.lua`.

---@class FSXRpcApi
FSX.rpc = {}

---@class FSXClientApi
FSX.client = {}

--- The local player's own fields the client SDK can hold, as far as
--- `[adapter] client_fields` names them.
---@alias FSXClientField 'profile'|'job'|'groups'|'balance'|'accounts'|'status'|'session'|'inventory'|'licenses'

--- The client `inventory` field: the bag summary, with the bag's version and
--- stacks when the adapter tracks bags.
---@class FSXClientInventory: FSXBagSummary
---@field version? string
---@field items? FSXStack[] In slot order.

---@class FSXAskOptions
---@field timeoutMs? integer Default 10000, at most 60000.

--- Server: offer RPC `name` to clients. fsx_core checks each request first
--- (10 calls in a burst, then 5 per second per player; at most 64 KiB of
--- arguments and of reply). The handler runs in a coroutine of this
--- resource with the runtime's source: derive the actor from it with
--- FSX.actor(source), never from `args`. Return the reply, or nil and
--- `{ code, message }`. A handler error answers UNAVAILABLE. Returns an
--- idempotent dispose function.
---@param name string 1-64 of A-Z a-z 0-9 _ . : -, one resource each
---@param handler fun(source: integer, args: any): any, FSXError?
---@return fun()? dispose
---@return FSXError? err
function FSX.rpc.register(name, handler) end

--- Client: call a server RPC. OVERLOADED (with `retryAfterMs`) past the
--- rate, INVALID_ARGUMENT past 64 KiB, UNSUPPORTED for an unknown name,
--- the handler's error, or OUTCOME_UNKNOWN after `timeoutMs` (default
--- 10000, at most 60000): the handler may have run. Waits in a coroutine,
--- or pass a final callback.
---@param name string
---@param args any JSON-shaped values
---@param timeoutMs? integer
---@param callback? fun(value: any, err: FSXError?)
---@return any value
---@return FSXError? err
function FSX.rpc.call(name, args, timeoutMs, callback) end

--- Server: ask player `source`'s client SDK of this same resource for
--- `name` (its FSX.rpc.handle). At most 64 KiB of arguments and of reply;
--- DEADLINE_EXCEEDED after `options.timeoutMs`; STALE_SESSION when the
--- player leaves first; UNSUPPORTED when the client has no handler. Only
--- the first answer of that player to this request counts. A client's
--- value is input, never authority. Async.
---@param source integer
---@param name string 1-64 of A-Z a-z 0-9 _ . : -
---@param args any JSON-shaped values
---@param options? FSXAskOptions
---@param callback? fun(value: any, err: FSXError?)
---@return any value
---@return FSXError? err
function FSX.rpc.ask(source, name, args, options, callback) end

--- Client: answer this resource's server FSX.rpc.ask for `name`. The
--- handler runs in a coroutine and returns the reply, or nil and
--- `{ code, message }`; an error in it answers UNAVAILABLE. Returns an
--- idempotent dispose function.
---@param name string 1-64 of A-Z a-z 0-9 _ . : -, one handler each
---@param handler fun(args: any): any, FSXError?
---@return fun()? dispose
---@return FSXError? err
function FSX.rpc.handle(name, handler) end

--- Client: a copy of one of the local player's own fields, or nil before a
--- character is loaded or when `[adapter] client_fields` leaves it out.
--- Pushed only after a commit; never another player's. `inventory` is an
--- FSXClientInventory.
---@param field FSXClientField
---@return any value
function FSX.client.get(field) end

--- Client: whether the local player has a loaded character, as fsx_core
--- last said.
---@return boolean
function FSX.client.isLoaded() end

--- Client: `changed` calls `handler(fields)` with the names of the fields
--- that changed, after each push; `loaded` calls `handler()` once a
--- character is loaded; `unloaded` calls `handler(reason)` when it is gone
--- (`logout`, `dropped`, `fenced`, `link`, `stopped` or nil). With
--- `@fsx_core/client/lib.lua` loaded after the SDK, `enteringVehicle`,
--- `enteredVehicle` and `leftVehicle` call `handler({ vehicle, seat,
--- netId })`. Returns an idempotent dispose function.
---@param event 'changed'|'loaded'|'unloaded'|'enteringVehicle'|'enteredVehicle'|'leftVehicle'
---@param handler fun(arg: any)
---@return fun()? dispose
---@return FSXError? err
function FSX.client.on(event, handler) end

--- Server: send `fields` to the log sink of `category`: a built-in category
--- or one with a ConVar `fsx_log_webhook_<category>`. `title` becomes the
--- title; other names (at most 20) map to scalars or tables, cut to 512
--- characters each and 4096 in all, identifiers redacted. Each resource is
--- rate-limited (OVERLOADED). Local.
---@param category string 1-32 of a-z 0-9 _, starting with a letter
---@param fields table<string, any>
---@return boolean queued false without a sink for the category
---@return FSXError? err
function FSX.log(category, fields) end

-- ------------------------------------------------------------ platform services

--- Server: move joined player `source` to routing bucket `bucket`. With
--- session.write and a ready player, `session.bucket` is saved too (best
--- effort). Local.
---@param source integer
---@param bucket integer 0-2147483647
---@param options? FSXBucketOptions
---@return true? ok
---@return FSXError? err
function FSX.buckets.set(source, bucket, options) end

--- Server: a joined player's routing bucket, or nil. Local.
---@param source integer
---@return integer?
function FSX.buckets.get(source) end

--- Server: the joined players in a bucket by server ID, from the
--- adapter's index. Local.
---@param bucket integer
---@return integer[]? sources
---@return FSXError? err
function FSX.buckets.players(bucket) end

--- Server: move a server entity to a bucket. Local.
---@param entity integer
---@param bucket integer
---@param options? FSXBucketOptions
---@return true? ok
---@return FSXError? err
function FSX.buckets.setEntity(entity, bucket, options) end

--- Server: a bucket's entity lockdown mode and ambient population. Local.
---@param bucket integer
---@param mode 'strict'|'relaxed'|'inactive'
---@param population? boolean
---@return true? ok
---@return FSXError? err
function FSX.buckets.lockdown(bucket, mode, population) end

--- Server: every SDK command of every resource, for help menus. Local.
---@return FSXCommandInfo[]
function FSX.commands.list() end

--- Server: run `fn(info)` in a coroutine on a schedule: a five-field cron
--- expression, `{ at = 'HH:MM' }` or `{ every = seconds }` (1-604800), in
--- the server's local time. A missed run runs once, late. Local.
---@param spec FSXCronSpec
---@param fn fun(info: { id: integer, due: integer, at: integer })
---@return fun()? dispose
---@return FSXError? err
function FSX.cron(spec, fn) end

--- Server: one client event to many players (-1 for all), arguments
--- encoded once (at most 64 KiB as JSON), joined players once each,
--- batched over frames. Local.
---@param event string
---@param sources integer[]|-1
---@return integer? count
---@return FSXError? err
function FSX.triggerClients(event, sources, ...) end

--- Server: a token bucket per key in this resource. Local.
---@param key string|integer
---@param burst number At least 1.
---@param perSecond number Above 0.
---@return boolean? allowed nil for bad arguments
---@return integer|FSXError? waitMs Milliseconds until allowed, or the error.
function FSX.rateLimit(key, burst, perSecond) end

--- Server and client: the text for `key` from this resource's
--- `locales/<lang>.json`, the language from ConVar `fsx_locale` (default
--- `en`; `setr` for clients), then English, then the key. `{name}` takes
--- `vars.name`.
---@param key string A flat key or a dotted path
---@param vars? table<string, any>
---@return string
function FSX.locale(key, vars) end

-- ------------------------------------------------------------ client library
-- In `@fsx_core/client/lib.lua`, loaded after `@fsx_core/client/sdk.lua`.
-- Local to the game client; nothing runs every frame unless asked.

--- Vehicle properties, version 1. Every field is optional when applied:
--- a missing or invalid one leaves that part of the vehicle as it is.
--- Every value is one the core stores (FSX.vehicles.setProps): numbers are
--- non-negative integers and a stock (-1) mod, livery or tint is left out.
---@class FSXVehicleProps
---@field v integer 1
---@field model? integer The unsigned 32-bit model hash; other models are refused.
---@field plate? string 1-8 letters, digits or spaces.
---@field plateIndex? integer
---@field colours? (integer|false)[] primary, secondary, pearl, wheel, interior, dashboard
---@field rgb1? integer[] Custom primary { r, g, b }.
---@field rgb2? integer[] Custom secondary { r, g, b }.
---@field mods? table<string, integer> Mod type ("0"-"49", not the toggles 17-22) to index; stock left out.
---@field turbo? boolean
---@field xenon? integer|boolean Xenon colour 0-255, true for on without a colour, or false for off.
---@field smoke? integer[]|false Tyre smoke { r, g, b }, or false for off.
---@field livery? integer 0-255; none left out.
---@field roofLivery? integer 0-255; none left out.
---@field extras? table<string, boolean> Extra ID ("0"-"20") to on.
---@field neon? integer Bit mask: 1 left, 2 right, 4 front, 8 back.
---@field neonRgb? integer[]
---@field tint? integer Window tint 0-6; none left out.
---@field wheels? integer Wheel type.
---@field customTyres? boolean
---@field bulletproof? boolean
---@field drift? boolean
---@field body? integer 0-1000
---@field engine? integer 0-1000 (a burning engine is 0)
---@field tank? integer 0-1000
---@field dirt? integer 0-15
---@field fuel? integer Whole units, 0-1000

---@class FSXClientCache
---@field ped integer
---@field playerId integer
---@field serverId integer
---@field coords vector3 Read on demand.
---@field vehicle integer|false
---@field seat integer|false -1 is the driver.
---@field weapon integer|false A hash, false unarmed.
---@field mounted integer|false

--- The local state cache, updated every 250 ms. Read-only.
---@type FSXClientCache
FSX.client.cache = {}

---@class FSXProximityOptions
---@field filter? fun(entityOrPlayerId: integer, ped?: integer): boolean
---@field includeSelf? boolean Players: count the local player.
---@field includeOwn? boolean Vehicles: count the one the local player sits in.
---@field includePlayers? boolean Peds: count players' peds.

---@class FSXNearbyPlayer
---@field id integer The client player index.
---@field serverId integer
---@field ped integer
---@field coords vector3
---@field distance number

---@class FSXNearbyEntity
---@field entity integer
---@field coords vector3
---@field distance number

--- A zone or point as callbacks get it.
---@class FSXZone
---@field id integer
---@field kind 'point'|'sphere'|'box'|'poly'
---@field coords vector3 Its centre.
---@field data any The `data` option.
---@field inside boolean
---@field currentDistance? number Points: metres from the player at the last check.
---@field contains fun(self: FSXZone, coords: FSXCoords): boolean
---@field remove fun()

---@class FSXZoneOptions
---@field onEnter? fun(zone: FSXZone)
---@field onExit? fun(zone: FSXZone)
---@field inside? fun(zone: FSXZone) Every frame while inside.
---@field debug? boolean Draw the outline every frame.
---@field data? any

---@class FSXPointOptions: FSXZoneOptions
---@field coords FSXCoords
---@field distance number
---@field nearby? fun(point: FSXZone) Every frame while within `distance`.

---@class FSXSphereZoneOptions: FSXZoneOptions
---@field coords FSXCoords
---@field radius number

---@class FSXBoxZoneOptions: FSXZoneOptions
---@field coords FSXCoords The centre.
---@field size FSXCoords Full lengths along x, y and z.
---@field rotation? number Degrees about z.

---@class FSXPolyZoneOptions: FSXZoneOptions
---@field points FSXCoords[] At least 3.
---@field thickness? number Default 4, centred on the points' mean height.

--- Client: a sanitized copy of props: unknown, out-of-range and mistyped
--- fields dropped. nil and INVALID_ARGUMENT for a non-table or another
--- version.
---@param props table
---@return FSXVehicleProps? props
---@return FSXError? err
function FSX.client.cleanVehicleProps(props) end

--- Client: the vehicle's properties, compact (well under the 4 KiB of
--- FSX.vehicles.setProps).
---@param vehicle integer
---@return FSXVehicleProps? props
---@return FSXError? err
function FSX.client.getVehicleProps(vehicle) end

--- Client: apply props; each valid field is set, the rest left as is.
--- Refuses props of another model. Apply as the entity's owner.
---@param vehicle integer
---@param props FSXVehicleProps|table
---@return true? ok
---@return FSXError? err
function FSX.client.setVehicleProps(vehicle, props) end

--- Client, in a coroutine: load a model; its hash, or nil and
--- INVALID_ARGUMENT, NOT_YIELDABLE or DEADLINE_EXCEEDED after `timeoutMs`
--- (default 10000; a timed-out request is released).
---@param model string|integer
---@param timeoutMs? integer
---@return integer? hash
---@return FSXError? err
function FSX.client.requestModel(model, timeoutMs) end

--- Client, in a coroutine: load an animation dictionary (as requestModel).
---@param dict string
---@param timeoutMs? integer
---@return string? dict
---@return FSXError? err
function FSX.client.requestAnimDict(dict, timeoutMs) end

--- Client, in a coroutine: load a movement clip set (as requestModel).
---@param set string
---@param timeoutMs? integer
---@return string? set
---@return FSXError? err
function FSX.client.requestAnimSet(set, timeoutMs) end

--- Client, in a coroutine: load a named particle asset (as requestModel).
---@param asset string
---@param timeoutMs? integer
---@return string? asset
---@return FSXError? err
function FSX.client.requestPtfxAsset(asset, timeoutMs) end

--- Client, in a coroutine: load a streamed texture dictionary.
---@param dict string
---@param timeoutMs? integer
---@return string? dict
---@return FSXError? err
function FSX.client.requestTextureDict(dict, timeoutMs) end

--- Client, in a coroutine: load a weapon asset; its hash.
---@param weapon string|integer
---@param timeoutMs? integer
---@return integer? hash
---@return FSXError? err
function FSX.client.requestWeaponAsset(weapon, timeoutMs) end

--- Client, in a coroutine: load a scaleform movie; its handle.
---@param name string
---@param timeoutMs? integer
---@return integer? handle
---@return FSXError? err
function FSX.client.requestScaleform(name, timeoutMs) end

--- Client, in a coroutine: load a script audio bank.
---@param bank string
---@param timeoutMs? integer
---@return string? bank
---@return FSXError? err
function FSX.client.requestAudioBank(bank, timeoutMs) end

--- Client: release what a request loaded (a scaleform by its handle).
---@param kind 'model'|'animDict'|'animSet'|'ptfxAsset'|'textureDict'|'weaponAsset'|'scaleform'|'audioBank'
---@param asset string|integer
---@return boolean released false for an unknown kind or asset
function FSX.client.release(kind, asset) end

--- Client: call `fn(value, old)` whenever cache `key` changes. Returns an
--- idempotent dispose function.
---@param key 'ped'|'playerId'|'serverId'|'vehicle'|'seat'|'weapon'|'mounted'
---@param fn fun(value: any, old: any)
---@return fun()? dispose
---@return FSXError? err
function FSX.client.onCache(key, fn) end

--- Client: the closest other player within `maxDistance` (default
--- unlimited) of `coords` (default the local player).
---@param coords? FSXCoords
---@param maxDistance? number
---@param options? FSXProximityOptions
---@return integer? playerId
---@return integer? ped
---@return number? distance
function FSX.client.getClosestPlayer(coords, maxDistance, options) end

--- Client: other players within `maxDistance` (default 10), closest first.
---@param coords? FSXCoords
---@param maxDistance? number
---@param options? FSXProximityOptions
---@return FSXNearbyPlayer[]
function FSX.client.getNearbyPlayers(coords, maxDistance, options) end

--- Client: the closest vehicle, not the one the local player sits in
--- unless `includeOwn`.
---@param coords? FSXCoords
---@param maxDistance? number
---@param options? FSXProximityOptions
---@return integer? vehicle
---@return number? distance
function FSX.client.getClosestVehicle(coords, maxDistance, options) end

--- Client: vehicles within `maxDistance` (default 10), closest first.
---@param coords? FSXCoords
---@param maxDistance? number
---@param options? FSXProximityOptions
---@return FSXNearbyEntity[]
function FSX.client.getNearbyVehicles(coords, maxDistance, options) end

--- Client: the closest ped that is no player's (unless `includePlayers`).
---@param coords? FSXCoords
---@param maxDistance? number
---@param options? FSXProximityOptions
---@return integer? ped
---@return number? distance
function FSX.client.getClosestPed(coords, maxDistance, options) end

--- Client: peds within `maxDistance` (default 10), closest first.
---@param coords? FSXCoords
---@param maxDistance? number
---@param options? FSXProximityOptions
---@return FSXNearbyEntity[]
function FSX.client.getNearbyPeds(coords, maxDistance, options) end

--- Client: the closest object.
---@param coords? FSXCoords
---@param maxDistance? number
---@param options? FSXProximityOptions
---@return integer? object
---@return number? distance
function FSX.client.getClosestObject(coords, maxDistance, options) end

--- Client: objects within `maxDistance` (default 10), closest first.
---@param coords? FSXCoords
---@param maxDistance? number
---@param options? FSXProximityOptions
---@return FSXNearbyEntity[]
function FSX.client.getNearbyObjects(coords, maxDistance, options) end

--- Client: a point. The scheduler checks the zones of the player's 64 m
--- grid cell every 250 ms. Returns the remove function (which exits a
--- zone the player is in) and the zone.
---@param options FSXPointOptions
---@return fun()? remove
---@return FSXZone|FSXError zone
function FSX.client.addPoint(options) end

--- Client: a sphere zone (as addPoint).
---@param options FSXSphereZoneOptions
---@return fun()? remove
---@return FSXZone|FSXError zone
function FSX.client.addSphereZone(options) end

--- Client: a box zone, rotated about z (as addPoint).
---@param options FSXBoxZoneOptions
---@return fun()? remove
---@return FSXZone|FSXError zone
function FSX.client.addBoxZone(options) end

--- Client: a polygon zone with a thickness (as addPoint).
---@param options FSXPolyZoneOptions
---@return fun()? remove
---@return FSXZone|FSXError zone
function FSX.client.addPolyZone(options) end

--- Client: diagnostics of the zone scheduler.
---@return { zones: integer, cells: integer, checked: integer }
function FSX.client.zoneStats() end

--- Client, in a coroutine: cast a ray from the gameplay camera along its
--- view, ignoring the local ped.
---@param flags? integer Shape-test flags, default 511.
---@param distance? number Default 10.
---@return boolean? hit
---@return integer|FSXError|nil entity
---@return vector3? coords
---@return vector3? normal
---@return integer? material
function FSX.client.raycastFromCamera(flags, distance) end

---@class FSXAnimOptions
---@field ped? integer Default the local ped.
---@field blendIn? number
---@field blendOut? number
---@field duration? integer Milliseconds; -1 for the clip's length.
---@field flag? integer
---@field rate? number
---@field wait? boolean Default true: return when it ends.
---@field timeoutMs? integer For loading the dictionary.

--- Client, in a coroutine: load the dictionary, play the clip, wait for
--- it and release the dictionary.
---@param dict string
---@param clip string
---@param options? FSXAnimOptions
---@return true? ok
---@return FSXError? err
function FSX.client.playAnim(dict, clip, options) end

--- Client, in a coroutine: move the local player (and the vehicle he
--- drives) with a fade, collision loading and ground finding. options:
--- fade (ms, default 500), ground (default true), timeoutMs (5000).
---@param coords FSXCoords
---@param heading? number
---@param options? { fade?: integer, ground?: boolean, timeoutMs?: integer }
---@return vector3? coords Where the player ended.
---@return FSXError? err
function FSX.client.teleport(coords, heading, options) end

---@class FSXBlipOptions
---@field coords? FSXCoords
---@field entity? integer
---@field sprite? integer
---@field colour? integer
---@field scale? number
---@field name? string
---@field shortRange? boolean Default true.
---@field route? boolean
---@field routeColour? integer
---@field display? integer

--- Client: a map blip; removed when this resource stops.
---@param options FSXBlipOptions
---@return integer? blip
---@return FSXError? err
function FSX.client.addBlip(options) end

--- Client: remove a blip. Whether it existed.
---@param blip integer
---@return boolean
function FSX.client.removeBlip(blip) end

--- Client: draw text at a world position this frame.
---@param coords FSXCoords
---@param text string
---@param options? { scale?: number, font?: integer, colour?: integer[], outline?: boolean }
---@return boolean drawn
function FSX.client.drawText3D(coords, text, options) end

--- Client: draw a marker this frame.
---@param options { coords: FSXCoords, type?: integer, dir?: FSXCoords, rotation?: FSXCoords, size?: FSXCoords, colour?: integer[], bob?: boolean, faceCamera?: boolean, rotate?: boolean, drawOnEntities?: boolean }
---@return boolean drawn
function FSX.client.drawMarker(options) end

--- An ordered read of one granted field after every earlier commit. Async.
---@param actor FSXActor
---@param field FSXField
---@param callback? fun(fresh: FSXFresh?, err: FSXError?)
---@return FSXFresh? fresh
---@return FSXError? err
function FSX.readFresh(actor, field, callback) end

--- Register a local event handler. Returns an idempotent dispose function.
---@param event FSXEvent
---@param handler fun(payload: FSXEventPayload)
---@param filter? FSXEventFilter
---@return fun()? dispose
---@return FSXError? err
function FSX.on(event, handler, filter) end

--- List the account's characters in slot order. Async.
---@param account FSXAccount
---@param callback? fun(list: FSXCharacter[]?, err: FSXError?)
---@return FSXCharacter[]? list
---@return FSXError? err
function FSX.character.list(account, callback) end

--- Durable. Mint the operation ID once with FSX.operation.new and reuse it
--- for every retry of this order. Async.
---@param account FSXAccount
---@param input FSXCreateInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.character.create(account, input, operationId, callback) end

--- Complete a character's missing profile once. Durable; needs character.create.
---@param account FSXAccount
---@param input { characterId: string, profile: FSXProfileInput }
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.character.setProfile(account, input, operationId, callback) end

--- Soft-delete an unselected character owned by the account.
---@param account FSXAccount
---@param input { characterId: string }
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.character.delete(account, input, operationId, callback) end

--- Returns a ready actor once the character's view is installed. Async.
---@param account FSXAccount
---@param characterId string
---@param callback? fun(actor: FSXActor?, err: FSXError?)
---@return FSXActor? actor
---@return FSXError? err
function FSX.character.select(account, characterId, callback) end

--- Returns a new selecting-account handle. Async.
---@param actor FSXActor
---@param callback? fun(account: FSXAccount?, err: FSXError?)
---@return FSXAccount? account
---@return FSXError? err
function FSX.character.logout(actor, callback) end

--- Mint an operation ID in the open era. Local. Returns nil and
--- UNAVAILABLE while the core link is down, or nil and STALE_SESSION for a
--- handle that is no longer current. Check it before sending:
--- `local id, err = FSX.operation.new(actor); if not id then ... err.code ... end`
---@param actorOrAccount FSXHandle? nil for a resource-level write
---@return string? id `op.<era>.<32 hex>`
---@return FSXError? err
function FSX.operation.new(actorOrAccount) end

--- The receipt for an operation ID in this actor's and resource's scope. Async.
---@param actorOrAccount FSXHandle? nil for this resource's resource-level operations
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.operation.get(actorOrAccount, operationId, callback) end

--- Settle an uncertain operation by its original ID: the existing receipt,
--- or a cancellation that a late original can never override. Async.
---@param actorOrAccount FSXHandle? nil for this resource's resource-level operations
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.operation.resolve(actorOrAccount, operationId, callback) end

--- One page of this resource's receipts for the actor, newest first. Async.
---@param actorOrAccount FSXHandle
---@param cursor? string
---@param callback? fun(page: FSXPage?, err: FSXError?)
---@return FSXPage? page
---@return FSXError? err
function FSX.operation.recent(actorOrAccount, cursor, callback) end

--- Whether this resource holds a capability of an enabled module. Local;
--- the core still checks every operation.
---@param name string
---@return boolean? held
---@return FSXError? err
function FSX.hasCapability(name) end

--- Local and advisory: whether a ready actor holds the group at minGrade or
--- above. false is a successful answer. Requires groups.read; NOT_READY
--- while the view is repaired. Never authorizes a mutation.
---@param actor FSXActor
---@param groupId string
---@param minGrade? integer 0 to 255, default 0
---@return boolean? held
---@return FSXError? err
function FSX.groups.has(actor, groupId, minGrade) end

--- Local and advisory: ready members of the group, or with dutyOnly those
--- on duty with it as their primary job. Ready players only; 0 is a
--- successful answer. Requires groups.read. Never authorizes a mutation.
---@param groupId string
---@param dutyOnly? boolean
---@return integer? count
---@return FSXError? err
function FSX.groups.count(groupId, dutyOnly) end

---@class FSXMembersInput
---@field groupId string
---@field cursor? string
---@field name? string 1 to 48 characters, matched case-insensitively in display names.
---@class FSXMember
---@field characterId string
---@field displayName string
---@field grade integer
---@field online boolean The character is selected now.
---@class FSXMembersPage
---@field groupId string
---@field items FSXMember[] In character ID order, up to 32.
---@field nextCursor? string

--- A page of a group's members, offline ones included. The actor must manage
--- the group, else POLICY_DENIED. Requires groups.read.
---@param actor FSXActor
---@param input FSXMembersInput
---@param callback? fun(page: FSXMembersPage?, err: FSXError?)
---@return FSXMembersPage? page
---@return FSXError? err
function FSX.groups.members(actor, input, callback) end

--- Resource-level: a page of a group's members for staff tools. Requires
--- groups.read_any.
---@param input FSXMembersInput
---@param callback? fun(page: FSXMembersPage?, err: FSXError?)
---@return FSXMembersPage? page
---@return FSXError? err
function FSX.groups.membersAny(input, callback) end

---@class FSXAssignAnyInput
---@field targetId string
---@field groupId string
---@field grade integer
---@field expectedGrade integer|'absent'
---@field reason string 1 to 48 characters of a-z 0-9 . _ -
---@class FSXRemoveAnyInput
---@field targetId string
---@field groupId string
---@field expectedGrade integer
---@field reason string
---@class FSXSetPrimaryAnyInput
---@field targetId string
---@field groupId string
---@field reason string

--- Durable, resource-level staff assignment on any character without a
--- manager actor. Requires groups.manage_any; the receipt is this resource's
--- (FSX.operation.new(nil)). Async.
---@param input FSXAssignAnyInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.groups.assignAny(input, operationId, callback) end

--- Durable, resource-level staff removal. Requires groups.manage_any. Async.
---@param input FSXRemoveAnyInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.groups.removeAny(input, operationId, callback) end

--- Durable, resource-level: the target's primary of the group's type.
--- Requires groups.manage_any. Async.
---@param input FSXSetPrimaryAnyInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.groups.setPrimaryAny(input, operationId, callback) end

---@class FSXCatalogGrade
---@field grade integer
---@field label string
---@field salary string Minor units.
---@field offDutyPay? string Minor units paid off duty instead of the payroll ratio.
---@class FSXCatalogGroup
---@field label string
---@field type string
---@field managerMinGrade? integer nil: no grade manages the group.
---@field defaultDuty boolean
---@field account boolean
---@field accountMinGrade? integer
---@field grades FSXCatalogGrade[]
---@class FSXCatalogType
---@field maxMemberships integer
---@field primary boolean
---@class FSXGroupCatalog
---@field configDigest string
---@field types table<string, FSXCatalogType>
---@field groups table<string, FSXCatalogGroup>

--- Local: every configured group and type, cached by the adapter when this
--- resource registered. Requires groups.read.
---@return FSXGroupCatalog? catalog
---@return FSXError? err
function FSX.groups.catalog() end

--- Local and advisory: ready players holding a group of the type, or with
--- dutyOnly those on duty in a job of that type, each counted once.
--- Requires groups.read.
---@param type string
---@param dutyOnly? boolean
---@return integer? count
---@return FSXError? err
function FSX.groups.countType(type, dutyOnly) end

--- Durable. Requires groups.manage for the group. Async.
---@param actor FSXActor
---@param input FSXAssignInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.groups.assign(actor, input, operationId, callback) end

--- Durable. Requires groups.manage for the group. Async.
---@param actor FSXActor
---@param input FSXRemoveInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.groups.remove(actor, input, operationId, callback) end

--- Durable. Requires groups.primary. Async.
---@param actor FSXActor
---@param input FSXSetPrimaryInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.groups.setPrimary(actor, input, operationId, callback) end

--- Session-only duty, guarded by the view revision. No receipt. Async.
---@param actor FSXActor
---@param enabled boolean
---@param expectedRev string|integer
---@param callback? fun(duty: FSXDuty?, err: FSXError?)
---@return FSXDuty? duty
---@return FSXError? err
function FSX.groups.setDuty(actor, enabled, expectedRev, callback) end

--- Durable. Requires money.transfer. Async.
---@param actor FSXActor
---@param input FSXTransferInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.money.transfer(actor, input, operationId, callback) end

--- Durable. Requires money.move. Between two kinds of the actor. Async.
---@param actor FSXActor
---@param input FSXMoneyMoveInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.money.move(actor, input, operationId, callback) end

--- Durable. Requires money.pay. Beyond the limits of
--- `[resources.<name>.budgets]`, if there are any, the receipt is declined
--- BUDGET_EXCEEDED.
--- Async.
---@param actor FSXActor
---@param input FSXPayInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.money.pay(actor, input, operationId, callback) end

--- Durable. Requires money.charge. Declined INSUFFICIENT_FUNDS. Async.
---@param actor FSXActor
---@param input FSXChargeInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.money.charge(actor, input, operationId, callback) end

--- One page of the actor's ledger entries, newest first. Requires
--- money.read. Async.
---@param actor FSXActor
---@param kind? string One account kind; nil for all.
---@param cursor? string
---@param callback? fun(page: FSXHistoryPage?, err: FSXError?)
---@return FSXHistoryPage? page
---@return FSXError? err
function FSX.money.history(actor, kind, cursor, callback) end

--- A group account's balance. Requires money.read and the actor at the
--- group's account_min_grade (otherwise POLICY_DENIED). Async.
---@param actor FSXActor
---@param groupId string
---@param callback? fun(balance: FSXGroupBalance?, err: FSXError?)
---@return FSXGroupBalance? balance
---@return FSXError? err
function FSX.money.groupBalance(actor, groupId, callback) end

--- Durable. Requires money.move; a withdrawal needs the actor at the
--- group's account_min_grade. Async.
---@param actor FSXActor
---@param input FSXGroupMoveInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.money.groupMove(actor, input, operationId, callback) end

---@class FSXPayAnyInput Exactly one of characterId and groupId.
---@field characterId? string
---@field groupId? string A group with an account.
---@field kind? string An account kind; the default kind when absent.
---@field amount string Minor units, a decimal string.
---@field reason string 1-48 of a-z 0-9 . _ -

---@class FSXChargeAnyInput: FSXPayAnyInput
---@field toGroup? string A group with an account; without it, the sink.

---@class FSXAnyBalance
---@field characterId? string
---@field groupId? string
---@field accounts table<string, string> Minor units per kind; a group has only the default kind.
---@field defaultAccount string
---@field currency string

--- Durable, resource-level. Requires money.pay_any. Beyond the limits of
--- `[resources.<name>.budgets]`, if there are any, the receipt is declined
--- BUDGET_EXCEEDED; FSX.money.pay counts against the same ones. A deleted character is declined
--- RECIPIENT_UNAVAILABLE. Async.
---@param input FSXPayAnyInput
---@param operationId string From FSX.operation.new(nil).
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.money.payAny(input, operationId, callback) end

--- Durable, resource-level. Requires money.charge_any. Declined
--- INSUFFICIENT_FUNDS beyond the kind's floor, or zero for a group. Async.
---@param input FSXChargeAnyInput
---@param operationId string From FSX.operation.new(nil).
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.money.chargeAny(input, operationId, callback) end

--- Resource-level. Requires money.read_any. A character online or not, or
--- a group account. Async.
---@param input { characterId?: string, groupId?: string }
---@param callback? fun(balance: FSXAnyBalance?, err: FSXError?)
---@return FSXAnyBalance? balance
---@return FSXError? err
function FSX.money.balanceAny(input, callback) end

--- Durable. Requires invoice.send. The result has invoiceId and status
--- 'open'; at most 50 open invoices per recipient. Async.
---@param actor FSXActor
---@param input FSXInvoiceInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.invoice.create(actor, input, operationId, callback) end

--- Durable. Requires invoice.pay. Pays from the actor's default kind; a
--- closed invoice is declined STATE_CHANGED. Async.
---@param actor FSXActor
---@param input FSXInvoiceRef
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.invoice.pay(actor, input, operationId, callback) end

--- Durable. Requires invoice.send; only by its sender. Async.
---@param actor FSXActor
---@param input FSXInvoiceRef
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.invoice.cancel(actor, input, operationId, callback) end

--- One page of the actor's received or sent invoices. Requires
--- money.read. Async.
---@param actor FSXActor
---@param role 'received'|'sent'
---@param cursor? string
---@param callback? fun(page: FSXInvoicePage?, err: FSXError?)
---@return FSXInvoicePage? page
---@return FSXError? err
function FSX.invoice.list(actor, role, cursor, callback) end

---@class FSXResourceInvoiceInput
---@field toCharacterId string
---@field amount string Minor units, a decimal string.
---@field reason string 1-48 of a-z 0-9 . _ -
---@field fromLabel string 1-64 printable characters, no quotes or backslashes.
---@field toGroup? string A group with an account; without it, the sink.

--- Durable, resource-level. Requires invoice.send_any. The result has
--- invoiceId, status 'open', fromResource and fromLabel; paid by the
--- recipient with FSX.invoice.pay like any invoice. Async.
---@param input FSXResourceInvoiceInput
---@param operationId string From FSX.operation.new(nil).
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.invoice.createAny(input, operationId, callback) end

--- Durable, resource-level. Requires invoice.send_any; only an invoice
--- this resource issued, others look missing. Async.
---@param input { invoiceId: string }
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.invoice.cancelAny(input, operationId, callback) end

--- One page of the actor's bag, or of a stash this resource may open or a
--- drop. Requires inventory.read; a stash outside the resource's `stashes`
--- is FORBIDDEN, and outside its group policy POLICY_DENIED. Async: pass
--- nil as the callback to wait in a coroutine.
---@param actor FSXActor
---@param cursor? string
---@param callback? fun(page: FSXContainerPage?, err: FSXError?)
---@param container? FSXContainerRef Default: the actor's bag.
---@return FSXContainerPage? page
---@return FSXError? err
function FSX.inventory.list(actor, cursor, callback, container) end

--- Durable. Requires inventory.move. Async.
---@param actor FSXActor
---@param input FSXMoveInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.inventory.move(actor, input, operationId, callback) end

--- Durable. Requires inventory.transfer, and for a stash the resource's
--- `stashes` list. Establish reach from server-side positions first. Async.
---@param actor FSXActor
---@param input FSXContainerTransferInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.inventory.transfer(actor, input, operationId, callback) end

--- Durable. Requires inventory.drop and `[inventory.drops]`. The result
--- has dropId, version, bagVersion and expiresAt. Async.
---@param actor FSXActor
---@param input FSXDropInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.inventory.drop(actor, input, operationId, callback) end

--- Durable. Requires inventory.give; the recipient must be selected in a
--- live session (otherwise a declined RECIPIENT_UNAVAILABLE receipt).
--- Establish distance from server-side positions first. Async.
---@param actor FSXActor
---@param input FSXGiveInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.inventory.give(actor, input, operationId, callback) end

--- Resource-level: one page of open drops. Requires inventory.read. Async.
---@param cursor? string
---@param callback? fun(page: FSXDropPage?, err: FSXError?)
---@return FSXDropPage? page
---@return FSXError? err
function FSX.inventory.drops(cursor, callback) end

--- Resource-level: every item and stash definition and the drop settings,
--- all pages read into one value. Requires inventory.read. Async.
---@param callback? fun(catalog: FSXCatalog?, err: FSXError?)
---@return FSXCatalog? catalog
---@return FSXError? err
function FSX.inventory.catalog(callback) end

--- Durable. Requires inventory.use. Uses the item in a slot of the actor's
--- bag: removes its `consume` units and applies its status changes in one
--- transaction. An item without a use is INVALID_ARGUMENT; a stale version
--- is STATE_CHANGED; fewer units than `consume` is OUT_OF_STOCK. Play any
--- interruptible animation first and call this only when it completes.
--- Async.
---@param actor FSXActor
---@param input FSXUseInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.inventory.use(actor, input, operationId, callback) end

--- What the inventory screen asks to use.
---@class FSXUseRequest
---@field slot integer
---@field itemId string
---@field instanceId? string The unique stack the screen showed.

--- The answer to a use request.
---@class FSXUseAnswer
---@field dispatched boolean false: the item has no handler; call FSX.inventory.use.
---@field result? any The handler's reply.

--- A use handler's context. `consume(operationId, callback?)` calls
--- FSX.inventory.use for this slot as the handler's resource.
---@class FSXUseContext
---@field source integer
---@field actor FSXActor
---@field slot integer
---@field itemId string
---@field instanceId? string
---@field metadata? table
---@field quantity integer
---@field label string
---@field expectedVersion string The bag version the request saw.
---@field requestedBy string The resource that asked.
---@field consume fun(operationId: string, callback?: fun(receipt: FSXReceipt?, err: FSXError?)): FSXReceipt?, FSXError?

--- Handle uses of `itemId`: accepted only when the catalog's
--- `[items.<id>.use] handler` names this resource. The handler runs in a
--- coroutine of this resource and returns the reply for the screen, or nil
--- and an error; it calls `ctx.consume` (inventory.use) itself. Returns an
--- idempotent dispose function.
---@param itemId string
---@param handler fun(ctx: FSXUseContext): any, FSXError?
---@return fun()? dispose
---@return FSXError? err
function FSX.inventory.onUse(itemId, handler) end

--- The inventory screen asks to use the item in a slot. Requires
--- inventory.use and inventory.read. Runs the handler resource's
--- FSX.inventory.onUse function, or answers `dispatched = false` for an
--- item without a handler. INVALID_ARGUMENT when the slot no longer holds
--- the item, NOT_READY while another use of this player is in flight,
--- UNAVAILABLE when the handler resource is not running, OUTCOME_UNKNOWN
--- when it did not answer in 30 s. Async.
---@param actor FSXActor
---@param input FSXUseRequest
---@param callback? fun(answer: FSXUseAnswer?, err: FSXError?)
---@return FSXUseAnswer? answer
---@return FSXError? err
function FSX.inventory.requestUse(actor, input, callback) end

--- Units of `itemId` in the actor's bag across slots. Requires
--- inventory.read. Async.
---@param actor FSXActor
---@param itemId string
---@param callback? fun(count: integer?, err: FSXError?)
---@return integer? count
---@return FSXError? err
function FSX.inventory.count(actor, itemId, callback) end

--- Whether the actor's bag holds at least `quantity` (default 1) of
--- `itemId`. Requires inventory.read. Async.
---@param actor FSXActor
---@param itemId string
---@param quantity? integer 1-1000000
---@param callback? fun(has: boolean?, err: FSXError?)
---@return boolean? has
---@return FSXError? err
function FSX.inventory.has(actor, itemId, quantity, callback) end

--- Whether `quantity` (default 1) of `itemId` fits in the actor's bag now:
--- mass, room in partial stacks, then free slots, as the core places a
--- grant. Advice: the core decides at the write. Requires inventory.read.
--- Async.
---@param actor FSXActor
---@param itemId string
---@param quantity? integer 1-1000000
---@param callback? fun(fits: boolean?, err: FSXError?)
---@return boolean? fits
---@return FSXError? err
function FSX.inventory.canCarry(actor, itemId, quantity, callback) end

--- Durable. Requires status.adjust. Applies a signed delta in thousandths
--- to one status, clamped to 0 and its maximum. The result is `{ statusId,
--- value, asOf }`. Async.
---@param actor FSXActor
---@param input FSXAdjustInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.status.adjust(actor, input, operationId, callback) end

--- The active terms of an allowed offer. Requires shop.read. Async.
---@param actor FSXActor
---@param offerId string
---@param callback? fun(offer: FSXOffer?, err: FSXError?)
---@return FSXOffer? offer
---@return FSXError? err
function FSX.shop.offer(actor, offerId, callback) end

--- Durable. Requires shop.buy and an allowed offer. Async.
---@param actor FSXActor
---@param input FSXPurchaseInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.shop.purchase(actor, input, operationId, callback) end

---@class FSXDataQuery
---@field characterId? string
---@field namespace? string
---@field keys? string[] Up to 16 keys.
---@field cursor? string
---@class FSXDataItem
---@field key string
---@field value table JSON object or array.
---@field version string Namespace-issued version.
---@class FSXDataPage
---@field characterId string
---@field namespace string
---@field items FSXDataItem[]
---@field nextCursor? string
---@class FSXDataSetInput
---@field characterId? string Requires data.write_any for another character.
---@field key string
---@field value? table Object or array; nil deletes.
---@field expectedVersion string|integer

--- Read one page of this character's data. Other namespaces need the
--- `data_read` allowlist; another character needs `data.read_any`.
---@param actor FSXActor
---@param input FSXDataQuery
---@param callback? fun(page: FSXDataPage?, err: FSXError?)
---@return FSXDataPage? page
---@return FSXError? err
function FSX.data.get(actor, input, callback) end

--- Durable compare-and-set in this resource's namespace. A stale version
--- returns a declined receipt with STATE_CHANGED. The value is
--- at most 8 KiB, nested at most 6 deep. Async.
---@param actor FSXActor
---@param input FSXDataSetInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.data.set(actor, input, operationId, callback) end

---@class FSXSharedQuery
---@field keys string[] 1 to 32 keys.
---@field namespace? string This resource's by default.
---@field cursor? string
---@class FSXSharedPage
---@field namespace string
---@field items FSXDataItem[]
---@field nextCursor? string
---@class FSXSharedListInput
---@field namespace? string
---@field prefix? string 0 to 48 characters of a-z 0-9 . _ -
---@field cursor? string
---@class FSXSharedKey
---@field key string
---@field version string
---@field size integer Bytes of the value.
---@class FSXSharedList
---@field namespace string
---@field items FSXSharedKey[] In key order, up to 64.
---@field nextCursor? string
---@class FSXSharedSetInput
---@field key string
---@field value? table Object or array; nil deletes.
---@field expectedVersion string|integer `0` for a new key.

--- Resource-level: named keys of a world namespace. Another namespace needs
--- `data_read`. Requires data.read_shared.
---@param input FSXSharedQuery
---@param callback? fun(page: FSXSharedPage?, err: FSXError?)
---@return FSXSharedPage? page
---@return FSXError? err
function FSX.data.getShared(input, callback) end

--- Resource-level: a page of a world namespace's keys. Requires
--- data.read_shared.
---@param input FSXSharedListInput
---@param callback? fun(page: FSXSharedList?, err: FSXError?)
---@return FSXSharedList? page
---@return FSXError? err
function FSX.data.listShared(input, callback) end

--- One page of this resource's namespace of the player's account, for a
--- selecting account or a ready actor. Requires data.read_account.
---@param actorOrAccount FSXHandle
---@param input { namespace?: string, keys?: string[], cursor?: string }
---@param callback? fun(page: table?, err: FSXError?)
---@return table? page
---@return FSXError? err
function FSX.data.getAccount(actorOrAccount, input, callback) end

--- Durable compare-and-set in this resource's namespace of the player's
--- account; value nil deletes. Requires data.write_account.
---@param actorOrAccount FSXHandle
---@param input FSXSharedSetInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.data.setAccount(actorOrAccount, input, operationId, callback) end

--- Durable, resource-level compare-and-set in this resource's world
--- namespace (at most 4,096 keys). The receipt is this resource's
--- (FSX.operation.new(nil)). Requires data.write_shared. Async.
---@param input FSXSharedSetInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.data.setShared(input, operationId, callback) end

---@class FSXSessionSaveInput
---@field position? FSXPosition Placement, heading in degrees 0 to 360.
---@field bucket? integer
---@field health? integer 0 to 1000
---@field armour? integer 0 to 1000
---@class FSXSessionStateInput
---@field dead? boolean
---@field lastStand? boolean

--- Unreceipted last-write-wins checkpoint, limited to once every five seconds.
---@param actor FSXActor
---@param input FSXSessionSaveInput
---@param callback? fun(result: { updatedAt: string }?, err: FSXError?)
---@return table? result
---@return FSXError? err
function FSX.session.save(actor, input, callback) end

--- Durable dead/last-stand state update.
---@param actor FSXActor
---@param input FSXSessionStateInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.session.setState(actor, input, operationId, callback) end

---@class FSXLookupQuery
---@field kind? string
---@field value? string
---@field characterId? string
---@class FSXLookup
---@field characterId string
---@field displayName string
---@field numbers table<string, string>
---@class FSXBanInput
---@field target table Exactly one of characterId or accountId.
---@field reason string
---@field durationMinutes integer 0 permanent, max 525600.
---@class FSXUnbanInput
---@field banId string
---@field reason string
---@class FSXBanQuery
---@field active? boolean
---@field cursor? string
---@class FSXBanCheckInput
---@field identifiers string[]

--- Resource-level active-character lookup; requires profile.lookup.
---@param input FSXLookupQuery
---@param callback? fun(result: FSXLookup?, err: FSXError?)
---@return FSXLookup? result
---@return FSXError? err
function FSX.character.lookup(input, callback) end

--- Durable account moderation; requires moderation.ban.
---@param actor FSXActor
---@param input FSXBanInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.moderation.ban(actor, input, operationId, callback) end

--- Durable ban lift; requires moderation.ban.
---@param actor FSXActor
---@param input FSXUnbanInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.moderation.unban(actor, input, operationId, callback) end

--- Page bans; requires moderation.read.
---@param actor FSXActor
---@param input FSXBanQuery
---@param callback? fun(page: table?, err: FSXError?)
---@return table? page
---@return FSXError? err
function FSX.moderation.bans(actor, input, callback) end

--- Resource-level account ban and staff check for the trusted adapter.
---@param input FSXBanCheckInput
---@param callback? fun(result: table?, err: FSXError?)
---@return table? result
---@return FSXError? err
function FSX.moderation.check(input, callback) end

---@class FSXBanAnyInput
---@field reason string Shown to the banned player.
---@field durationMinutes integer 0 permanent, max 525600.
---@field evidence string 1 to 512 characters, kept with the ban.

--- Durable, resource-level ban without a staff actor, for an anti-cheat.
--- `target` is a player source, a handle, or exactly one of `characterId`,
--- `accountId` or `sessionId`. The result is `{ banId, until, accountRef }`;
--- once it commits, every joined player of that account is dropped. A staff
--- account is refused. Requires moderation.ban_any; the receipt is this
--- resource's. Async.
---@param target integer|FSXHandle|table
---@param input FSXBanAnyInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.moderation.banAny(target, input, operationId, callback) end

-- ------------------------------------------------------------ licences

---@class FSXLicenseInput
---@field characterId string
---@field licenseId string A configured `[licenses.<id>]`.
---@field reason string 1 to 48 characters of a-z 0-9 . _ -
---@field until? integer|string Unix milliseconds (suspend only), at most a year ahead.
---@class FSXLicenseListItem
---@field licenseId string
---@field label string
---@field status 'active'|'suspended'|'revoked' Stored.
---@field effective 'active'|'suspended'|'expired'|'revoked' Now.
---@field valid boolean
---@field issuedAt string
---@field expiresAt string?
---@field suspendedUntil string?
---@field version string
---@class FSXLicenseCheck
---@field characterId string
---@field displayName string
---@field licenses table<string, { label: string, status: string, valid: boolean, expiresAt: string?, suspendedUntil: string? }>

--- Durable: issue or renew a licence. With an actor, the player must hold
--- one of the licence's issuer groups at its grade (else declined
--- POLICY_DENIED); with nil, it is this resource's call and also needs
--- licenses.manage. Requires licenses.issue. Async.
---@param actor FSXActor?
---@param input FSXLicenseInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.licenses.issue(actor, input, operationId, callback) end

--- Durable: suspend a licence until `input.until`. As FSX.licenses.issue.
---@param actor FSXActor?
---@param input FSXLicenseInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.licenses.suspend(actor, input, operationId, callback) end

--- Durable: revoke a licence. As FSX.licenses.issue.
---@param actor FSXActor?
---@param input FSXLicenseInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.licenses.revoke(actor, input, operationId, callback) end

--- Resource-level: a character's configured licences. Requires licenses.read.
---@param input { characterId: string }
---@param callback? fun(result: { characterId: string, items: FSXLicenseListItem[] }?, err: FSXError?)
---@return table? result
---@return FSXError? err
function FSX.licenses.list(input, callback) end

--- Resource-level police check by characterId or a public number
--- (`kind`, `value`), optionally one `licenseId`. Requires licenses.read.
---@param input { characterId?: string, kind?: string, value?: string, licenseId?: string }
---@param callback? fun(result: FSXLicenseCheck?, err: FSXError?)
---@return FSXLicenseCheck? result
---@return FSXError? err
function FSX.licenses.check(input, callback) end

-- ------------------------------------------------------------ character admin

--- Durable, resource-level staff rename; names only with a profile; a
--- selected character is declined STATE_CHANGED. Requires character.admin.
---@param input { characterId: string, displayName: string, firstName?: string, lastName?: string, reason: string }
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.character.rename(input, operationId, callback) end

--- Durable, resource-level: hide a character for good; its ledgers stay.
--- Requires character.admin.
---@param input { characterId: string, reason: string }
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.character.forceDelete(input, operationId, callback) end

--- Durable, resource-level: the character slots (1 to 16) of a character's
--- account. Requires character.admin.
---@param input { characterId: string, slots: integer, reason: string }
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.character.setSlots(input, operationId, callback) end

-- ------------------------------------------------------------ unique items

--- Issue items into a bag (`inventory.grant`).
---@class FSXGrantInput
---@field characterId? string Another active character's bag; default the actor's.
---@field itemId string
---@field quantity integer 1-100 per call.
---@field metadata? table Unique items only: at most 1 KiB, keys a-z 0-9 _, nested at most 2 deep.
---@field reason string 1-48 characters of a-z 0-9 . _ -

--- A committed grant's result. instanceIds and metadata only for unique items.
---@class FSXGrantResult
---@field characterId string
---@field itemId string
---@field quantity integer
---@field version string The bag version after the grant.
---@field instanceIds? string[]
---@field metadata? table

--- Remove items from a bag slot (`inventory.take`).
---@class FSXTakeInput
---@field characterId? string
---@field slot integer
---@field itemId string
---@field quantity integer 1-100 per call.
---@field expectedVersion string|integer The bag version as last listed.
---@field reason string 1-48 characters of a-z 0-9 . _ -
---@field instanceId? string Names a unique stack.

---@class FSXTakeResult
---@field characterId string
---@field itemId string
---@field quantity integer
---@field reason string
---@field version string
---@field slots table The changed slots.
---@field instanceId? string
---@field metadata? table

--- Replace a unique instance's metadata (`inventory.setMetadata`).
---@class FSXSetMetadataInput
---@field characterId? string
---@field slot integer
---@field instanceId string
---@field metadata table
---@field expectedVersion string|integer The bag version as last listed.

---@class FSXSetMetadataResult
---@field characterId string
---@field slot integer
---@field itemId string
---@field instanceId string
---@field metadata table
---@field version string

--- Durable. Requires inventory.grant and a `grant_items_per_hour` entry for
--- the item (FORBIDDEN without one). Declined BUDGET_EXCEEDED past the
--- budget, NO_CAPACITY when it does not fit, RECIPIENT_UNAVAILABLE for an
--- inactive character. The result is an FSXGrantResult. Async.
---@param actor FSXActor
---@param input FSXGrantInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.inventory.grant(actor, input, operationId, callback) end

--- Durable. Requires inventory.take. Removes items with no destination; a
--- stale version is STATE_CHANGED. The result is an FSXTakeResult. Async.
---@param actor FSXActor
---@param input FSXTakeInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.inventory.take(actor, input, operationId, callback) end

--- Durable. Requires inventory.metadata. The result is an
--- FSXSetMetadataResult. Async.
---@param actor FSXActor
---@param input FSXSetMetadataInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.inventory.setMetadata(actor, input, operationId, callback) end

--- Remove units of one item across bag slots (`inventory.takeItem`).
---@class FSXTakeItemInput
---@field characterId? string Default: the actor.
---@field itemId string
---@field quantity integer 1-100 per call.
---@field metadata? table Unique items: instances holding every key.
---@field reason string 1-48 characters of a-z 0-9 . _ -

---@class FSXTakeItemResult
---@field characterId string
---@field itemId string
---@field quantity integer
---@field reason string
---@field version string
---@field slots table The changed slots `{ slot, itemId, quantity }`.
---@field instanceIds? string[]

---@class FSXBagLimitInput
---@field characterId? string Default: the actor.
---@field slotLimit integer
---@field massLimitG integer

---@class FSXBagLimitResult
---@field characterId string
---@field slotLimit integer
---@field massLimitG integer
---@field version string

--- Durable. Requires inventory.take. Removes `quantity` units across slots in
--- ascending order in one transaction. Declined OUT_OF_STOCK,
--- RECIPIENT_UNAVAILABLE, or LIMIT_EXCEEDED past 16 instances. The result is
--- an FSXTakeItemResult. Async.
---@param actor FSXActor
---@param input FSXTakeItemInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.inventory.takeItem(actor, input, operationId, callback) end

---@class FSXGrantToInput
---@field container FSXContainerRef A stash this resource defined, or a vehicle part.
---@field itemId string
---@field quantity integer 1-100 per call, at most 16 of a unique item.
---@field metadata? table Unique items only.
---@field reason string 1-48 characters of a-z 0-9 . _ -

---@class FSXTakeFromInput
---@field container FSXContainerRef A stash this resource defined, or a vehicle part.
---@field itemId string
---@field quantity integer 1-100 per call.
---@field slot? integer Only this slot.
---@field metadata? table Unique items: instances holding every key.
---@field reason string 1-48 characters of a-z 0-9 . _ -

---@class FSXContainerChangeResult
---@field container FSXContainerRef
---@field itemId string
---@field quantity integer
---@field version string The container's new version.
---@field instanceIds? string[]
---@field metadata? table The metadata of granted unique items.

--- Durable, resource-level. Requires inventory.grant_container
--- and a `grant_items_per_hour` entry for the item, one budget with
--- FSX.inventory.grant; a vehicle part also requires vehicle.read.
--- FORBIDDEN for a stash another resource or the configuration defined.
--- Declined BUDGET_EXCEEDED or NO_CAPACITY. The result is an
--- FSXContainerChangeResult. Async.
---@param input FSXGrantToInput
---@param operationId string From FSX.operation.new(nil).
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.inventory.grantTo(input, operationId, callback) end

--- Durable, resource-level. Requires inventory.take_container; containers as
--- for FSX.inventory.grantTo. Declined OUT_OF_STOCK, or LIMIT_EXCEEDED past
--- 16 instances. The result is an FSXContainerChangeResult. Async.
---@param input FSXTakeFromInput
---@param operationId string From FSX.operation.new(nil).
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.inventory.takeFrom(input, operationId, callback) end

--- One page of a stash this resource defined or of a vehicle part. Requires
--- inventory.read_container, and vehicle.read for a vehicle part. Async.
---@param container FSXContainerRef
---@param cursor? string
---@param callback? fun(page: FSXContainerPage?, err: FSXError?)
---@return FSXContainerPage? page
---@return FSXError? err
function FSX.inventory.listContainer(container, cursor, callback) end

--- Durable. Requires inventory.capacity. Declined LIMIT_EXCEEDED below the
--- bag's contents. The result is an FSXBagLimitResult. Async.
---@param actor FSXActor
---@param input FSXBagLimitInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.inventory.setBagLimit(actor, input, operationId, callback) end

-- ------------------------------------------------------------ vehicles

--- A vehicle (`vehicle.list`, `vehicle.get`).
---@class FSXVehicle
---@field vehicleId string
---@field model string 1-32 characters of a-z 0-9 _
---@field plate string Unique.
---@field vin string 17 characters, unique.
---@field owner string The owner's character ID, or group ID for a group owner.
---@field ownerKind 'character'|'group'
---@field minGrade? integer A group owner's minimum grade.
---@field keys string[] Key holders' character IDs, at most 8.
---@field stored string `garage:<id>`, `impound` or `out`.
---@field class string The storage class.
---@field props table At most 4 KiB of JSON.
---@field version string Decimal version.

---@class FSXVehiclePage
---@field items FSXVehicle[]
---@field nextCursor? string Pass back for the next page.

--- Exactly one of vehicleId and plate.
---@class FSXVehicleQuery
---@field vehicleId? string
---@field plate? string

---@class FSXRegisterVehicleInput
---@field characterId? string The owner; default the actor.
---@field groupId? string A group owner instead of a character.
---@field minGrade? integer With groupId: the grade members need, 0-255.
---@field model string
---@field props? table
---@field class? string A configured storage class; default `default`.
---@field stored? string Default `garage:<first configured garage>`.

--- A committed registration's result.
---@class FSXVehicleRegistered
---@field vehicleId string
---@field plate string
---@field vin string
---@field model string
---@field owner string
---@field class string
---@field stored string
---@field version string

---@class FSXVehicleStoredInput
---@field vehicleId string
---@field stored string `garage:<id>`, `impound` or `out`.
---@field expectedVersion string|integer The vehicle version as last read.

---@class FSXVehiclePropsInput
---@field vehicleId string
---@field props table
---@field expectedVersion string|integer

---@class FSXVehicleTransferInput
---@field vehicleId string
---@field toCharacterId? string Exactly one of toCharacterId and toGroupId.
---@field toGroupId? string
---@field minGrade? integer With toGroupId: the grade members need, 0-255.
---@field expectedVersion string|integer

---@class FSXVehicleKeysInput
---@field vehicleId string
---@field keys string[] At most 8 distinct character IDs.
---@field expectedVersion string|integer

--- A committed vehicle change's result.
---@class FSXVehicleChanged
---@field vehicleId string
---@field version string
---@field owner string
---@field stored string
---@field keys string[]

--- One page of the actor's owned and keyed vehicles. Requires vehicle.read. Async.
---@param actor FSXActor
---@param cursor? string
---@param callback? fun(page: FSXVehiclePage?, err: FSXError?)
---@return FSXVehiclePage? page
---@return FSXError? err
function FSX.vehicles.list(actor, cursor, callback) end

--- Resource-level: one vehicle by ID or plate. Requires vehicle.read. Async.
---@param input FSXVehicleQuery
---@param callback? fun(vehicle: FSXVehicle?, err: FSXError?)
---@return FSXVehicle? vehicle
---@return FSXError? err
function FSX.vehicles.get(input, callback) end

--- Durable. Requires vehicle.register and a `vehicles_per_hour` entry for the
--- model or `*` (FORBIDDEN without one). Declined BUDGET_EXCEEDED past the budget,
--- RECIPIENT_UNAVAILABLE for an inactive owner, LIMIT_EXCEEDED when no plate
--- is free. The result is an FSXVehicleRegistered. Async.
---@param actor FSXActor
---@param input FSXRegisterVehicleInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.vehicles.register(actor, input, operationId, callback) end

--- Durable. Requires vehicle.store; the owner or a key holder only, unless
--- the resource holds vehicle.store_any. With a nil actor it is
--- resource-level and needs vehicle.store_any; the receipt is this
--- resource's (FSX.operation.new(nil)). The result is an FSXVehicleChanged.
--- Async.
---@param actor FSXActor?
---@param input FSXVehicleStoredInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.vehicles.setStored(actor, input, operationId, callback) end

--- Durable. Requires vehicle.update; the owner or a key holder. With a nil
--- actor it is resource-level, for any vehicle, and also requires
--- vehicle.update_any; the receipt is this resource's
--- (FSX.operation.new(nil)). The result is an FSXVehicleChanged. Async.
---@param actor FSXActor?
---@param input FSXVehiclePropsInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.vehicles.setProps(actor, input, operationId, callback) end

--- Durable. Requires vehicle.transfer; owner only. Clears the keys. The
--- result is an FSXVehicleChanged. Async.
---@param actor FSXActor
---@param input FSXVehicleTransferInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.vehicles.transfer(actor, input, operationId, callback) end

--- Durable. Requires vehicle.keys; owner only. The result is an
--- FSXVehicleChanged. Async.
---@param actor FSXActor
---@param input FSXVehicleKeysInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.vehicles.setKeys(actor, input, operationId, callback) end

---@class FSXVehiclePlateInput
---@field vehicleId string
---@field plate string 1-8 capitals, digits or inner spaces.
---@field expectedVersion string|integer

---@class FSXVehicleDeregisterInput
---@field vehicleId string
---@field expectedVersion string|integer

--- Exactly one of characterId and groupId.
---@class FSXVehicleOwnerQuery
---@field characterId? string
---@field groupId? string
---@field cursor? string

--- Durable, resource-level. Requires vehicle.plate; the receipt is this
--- resource's (FSX.operation.new(nil)). The result is an FSXVehicleChanged.
--- Async.
---@param input FSXVehiclePlateInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.vehicles.setPlate(input, operationId, callback) end

---@class FSXRegisterAnyVehicleInput
---@field characterId? string Exactly one of characterId and groupId.
---@field groupId? string
---@field minGrade? integer With groupId: the grade members need, 0-255.
---@field model string 1-32 characters of a-z 0-9 _.
---@field plate? string 1-8 capitals, digits or inner spaces; default one from the pattern.
---@field props? table At most 4 KiB of JSON.
---@field class? string A configured storage class; default `default`.
---@field stored? string Default `garage:<first configured garage>`.

---@class FSXVehicleTransferAnyInput
---@field vehicleId string
---@field toCharacterId? string Exactly one of toCharacterId and toGroupId.
---@field toGroupId? string
---@field minGrade? integer With toGroupId: the grade members need, 0-255.
---@field expectedVersion string|integer
---@field reason string 1-64 characters of a-z 0-9 . _ -

--- Durable, resource-level. Requires vehicle.register_any and
--- a `vehicles_per_hour` entry for the model or `*` (FORBIDDEN without one).
--- Declined RECIPIENT_UNAVAILABLE for a deleted character, BUDGET_EXCEEDED
--- past the budget, SLOT_TAKEN for a plate in use, LIMIT_EXCEEDED when no
--- plate is free. The result is an FSXVehicleRegistered. Async.
---@param input FSXRegisterAnyVehicleInput
---@param operationId string From FSX.operation.new(nil).
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.vehicles.registerAny(input, operationId, callback) end

--- Durable, resource-level. Requires vehicle.transfer_any. Clears the keys.
--- Declined STATE_CHANGED for a stale version, RECIPIENT_UNAVAILABLE for a
--- deleted character or the owner it already has. The result is an
--- FSXVehicleChanged. Async.
---@param input FSXVehicleTransferAnyInput
---@param operationId string From FSX.operation.new(nil).
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.vehicles.transferAny(input, operationId, callback) end

--- Durable, resource-level: the vehicle leaves every read. Requires
--- vehicle.deregister. Async.
---@param input FSXVehicleDeregisterInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.vehicles.deregister(input, operationId, callback) end

--- Resource-level: one page of 8 vehicles of a character or group.
--- Requires vehicle.read. Async.
---@param input FSXVehicleOwnerQuery
---@param callback? fun(page: FSXVehiclePage?, err: FSXError?)
---@return FSXVehiclePage? page
---@return FSXError? err
function FSX.vehicles.listByOwner(input, callback) end

--- Resource-level: one page of 8 vehicles that are out. Requires
--- vehicle.read. Async.
---@param cursor? string
---@param callback? fun(page: FSXVehiclePage?, err: FSXError?)
---@return FSXVehiclePage? page
---@return FSXError? err
function FSX.vehicles.listOut(cursor, callback) end

-- ------------------------------------------------------------ joint accounts and stashes

---@alias FSXJointRole 'owner'|'manage'|'withdraw'|'deposit'|'view'

---@class FSXJointAccount
---@field accountId string
---@field number? string Its public number.
---@field label string
---@field ownerId string
---@field role FSXJointRole The actor's role.
---@field balance string Minor units as a decimal string.
---@field currency string

---@class FSXJointMember
---@field characterId string
---@field role FSXJointRole

---@class FSXJointAccountDetail: FSXJointAccount
---@field members FSXJointMember[]

---@class FSXJointAccountList
---@field items FSXJointAccount[]

---@class FSXJointCreateInput
---@field label string 1-48 characters without control characters.

---@class FSXJointMemberInput
---@field accountId string
---@field characterId string
---@field role? 'manage'|'withdraw'|'deposit'|'view' Not for removeMember.

---@class FSXJointMoveInput
---@field accountId string
---@field amount string Minor units as a canonical decimal string.

--- Exactly one of toCharacterId, toAccountId and toNumber.
---@class FSXJointTransferInput
---@field accountId string
---@field toCharacterId? string
---@field toAccountId? string
---@field toNumber? string A public number.
---@field amount string Minor units as a canonical decimal string.
---@field reason string 1-48 characters of a-z 0-9 . _ -

--- Durable: a joint account owned by the actor. Requires accounts.manage.
--- The result has accountId, label and number?. Async.
---@param actor FSXActor
---@param input FSXJointCreateInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.accounts.create(actor, input, operationId, callback) end

--- Durable: add a member with a role (never owner). Requires accounts.manage. Async.
---@param actor FSXActor
---@param input FSXJointMemberInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.accounts.addMember(actor, input, operationId, callback) end

--- Durable: remove a member. Requires accounts.manage. Async.
---@param actor FSXActor
---@param input FSXJointMemberInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.accounts.removeMember(actor, input, operationId, callback) end

--- Durable: change a member's role (never to owner). Requires accounts.manage. Async.
---@param actor FSXActor
---@param input FSXJointMemberInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.accounts.setRole(actor, input, operationId, callback) end

--- Durable: from the actor's default kind into the account. Requires
--- accounts.move; its money.changed notices reach the handlers first. Async.
---@param actor FSXActor
---@param input FSXJointMoveInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.accounts.deposit(actor, input, operationId, callback) end

--- Durable: from the account into the actor's default kind. Requires
--- accounts.move. Async.
---@param actor FSXActor
---@param input FSXJointMoveInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.accounts.withdraw(actor, input, operationId, callback) end

--- Durable: from the account to a character, another account or a public
--- number. Requires accounts.move. Async.
---@param actor FSXActor
---@param input FSXJointTransferInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.accounts.transfer(actor, input, operationId, callback) end

--- The actor's joint accounts. Requires money.read. Async.
---@param actor FSXActor
---@param callback? fun(list: FSXJointAccountList?, err: FSXError?)
---@return FSXJointAccountList? list
---@return FSXError? err
function FSX.accounts.list(actor, callback) end

--- One of the actor's joint accounts with its members. Requires money.read. Async.
---@param actor FSXActor
---@param accountId string
---@param callback? fun(account: FSXJointAccountDetail?, err: FSXError?)
---@return FSXJointAccountDetail? account
---@return FSXError? err
function FSX.accounts.get(actor, accountId, callback) end

--- One page of a joint account's ledger, newest first. Requires money.read. Async.
---@param actor FSXActor
---@param accountId string
---@param cursor? string
---@param callback? fun(page: FSXHistoryPage?, err: FSXError?)
---@return FSXHistoryPage? page
---@return FSXError? err
function FSX.accounts.history(actor, accountId, cursor, callback) end

--- A runtime stash's owner: a character, or a group with an optional
--- minimum grade and duty requirement.
---@class FSXStashOwner
---@field characterId? string
---@field groupId? string
---@field minGrade? integer 0-255, default 0.
---@field onDuty? boolean Default false.

---@class FSXStashDefineInput
---@field stashId string As a catalog key.
---@field label string 1-48 characters without control characters.
---@field slotLimit integer 1 to 64.
---@field massLimitG integer 1 to 1000000.
---@field owner? FSXStashOwner Nil: anyone the resource lets open it.

---@class FSXStashRef
---@field stashId string

--- Durable, resource-level: define or replace a runtime stash. Requires
--- stash.manage; the receipt is this resource's (FSX.operation.new(nil)). Async.
---@param input FSXStashDefineInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.stash.define(input, operationId, callback) end

--- Durable, resource-level: remove a runtime stash this resource defined.
--- Requires stash.manage. Async.
---@param input FSXStashRef
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.stash.remove(input, operationId, callback) end

---@class FSXPayrollInput
---@field characterId string
---@field paused boolean
---@field reason string 1-48 characters of a-z 0-9 . _ -

--- Durable, resource-level: pause or resume a character's payroll.
--- Requires money.manage_payroll; the receipt is this resource's. Async.
---@param input FSXPayrollInput
---@param operationId string
---@param callback? fun(receipt: FSXReceipt?, err: FSXError?)
---@return FSXReceipt? receipt
---@return FSXError? err
function FSX.money.setPayroll(input, operationId, callback) end

-- ------------------------------------------------------------ vehicle entities

---@class FSXSpawnOptions
---@field actor? FSXActor With it the vehicle is marked out (vehicle.store).
---@field operationId? string For the mark; minted when absent.
---@field markOut? boolean Default true with an actor.
---@field type? 'automobile'|'bike'|'boat'|'heli'|'plane'|'submarine'|'trailer'|'train' Default automobile.
---@field bucket? integer Routing bucket of the entity.
---@field persistent? boolean Spawn it again where it was if something else deletes it.
---@field warp? boolean Seat the actor's ped as the driver.

---@class FSXSpawned
---@field spawned boolean False when the core declined the mark (see receipt).
---@field vehicleId? string
---@field entity? integer
---@field netId? integer
---@field plate? string
---@field stored? string `out` once marked.
---@field receipt? FSXReceipt The mark's receipt.

---@class FSXDespawnOptions
---@field store? string|boolean `garage:<id>`, `impound`, or true for where it was before the spawn.
---@field actor? FSXActor Needed to store.
---@field operationId? string For the store; minted when absent.

---@class FSXDespawned
---@field despawned boolean False when the core declined the store (see receipt).
---@field vehicleId string
---@field stored? string
---@field receipt? FSXReceipt

---@class FSXVehicleEntity
---@field entity integer
---@field netId integer

--- An entity handle (tried first), a net ID, `{ entity }` or `{ netId }`.
---@alias FSXEntityRef integer|{ entity: integer }|{ netId: integer }

--- Spawn a registered vehicle: read it (vehicle.read), create the entity
--- with its plate, link it, send its props to the entity's owner and, with
--- an actor, mark it out (vehicle.store, owner or key holder). A declined
--- or failed mark deletes the entity again. INVALID_ARGUMENT (with
--- `netId`) when it is already spawned, NOT_READY while another spawn or
--- despawn of it runs. Async.
---@param vehicleId string
---@param coords FSXCoords
---@param heading? number Degrees.
---@param options? FSXSpawnOptions
---@param callback? fun(value: FSXSpawned?, err: FSXError?)
---@return FSXSpawned? value
---@return FSXError? err
function FSX.vehicles.spawn(vehicleId, coords, heading, options, callback) end

--- Despawn a spawned registered vehicle; with `store`, store it first
--- (vehicle.store) and delete the entity only after that committed. Async.
---@param ref FSXEntityRef
---@param options? FSXDespawnOptions
---@param callback? fun(value: FSXDespawned?, err: FSXError?)
---@return FSXDespawned? value
---@return FSXError? err
function FSX.vehicles.despawn(ref, options, callback) end

--- The vehicleId linked to an entity or net ID, or nil. Local; vehicle.read.
---@param ref FSXEntityRef
---@return string? vehicleId
---@return FSXError? err
function FSX.vehicles.fromEntity(ref) end

--- The spawned entity of a registered vehicle, or nil. Local; vehicle.read.
---@param vehicleId string
---@return FSXVehicleEntity? entity
---@return FSXError? err
function FSX.vehicles.entityOf(vehicleId) end
