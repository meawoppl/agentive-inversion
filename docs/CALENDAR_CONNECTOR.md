# Standalone calendar events

The existing Google OAuth calendar grant is reused. No browser login to Google,
source email, or work claim is required. In the hosted connection console the
owner can enable **Allow calendar writes** on a selected active agent connection.
This adds `calendar:write`; it is off by default, never auto-added to cron, and
can be disabled immediately. Reviewer connections cannot receive this grant.
`calendar_events_write:true` advertises endpoint availability; `calendar_write`
reports whether the current connection has permission. Legacy email proposals
continue unchanged through review.

- `GET /api/v1/calendar/calendars?account_id=UUID`: paginated provider calendar
  listing flattened into IDs, names, timezone and access roles (includes hidden).
- `GET /api/v1/calendar/event?account_id=UUID&calendar_id=ID&event_id=ID`:
  live event including its etag. Reads require `sources:read` and account access.
- `POST /api/v1/calendar/event` with `Idempotency-Key`: directly execute an
  explicitly requested creation or update. Requires `calendar:write`, an agent
  connection and access to the selected account. Google must allow writes to
  the specified calendar. `primary` selects that account's main calendar.

```json
{
  "account_id": "ACCOUNT_UUID",
  "calendar_id": "primary",
  "summary": "Personal appointment — working from home",
  "description": "Includes 30 minutes travel each way.",
  "location": null,
  "start": "2027-01-08T09:00:00-08:00",
  "end": "2027-01-08T11:00:00-08:00",
  "visibility": "private",
  "transparency": "opaque",
  "reason": "User requested a work-calendar block for the confirmed appointment."
}
```

For updates, also supply `event_id` and its current `etag`, plus the desired
values of the fields above. Description/location null clears those fields;
other provider fields are preserved by PATCH. Private/busy are the defaults.
This first version supports timed standalone events without guests. It rejects
recurring events, recurrence instances, special event types and guest-bearing
updates. It cannot send invitations, delete events or edit calendar ACLs.

An operation is recorded before contacting Google. Creation uses a stable
provider event ID. Updates use [Google's If-Match etag check](https://developers.google.com/workspace/calendar/api/guides/version-resources)
to avoid overwriting intervening edits. Reusing a key with different parameters
is a conflict. After a timeout, retry the **same key and body**: pending requests
only read back the operation marker, never repeat a potentially applied update.
Unresolved operations require inspection; don't invent a new key to bypass them.
Successful retries return the durable receipt, not a new event. The audit table
stores account/connection, request/reason, status, timestamps and provider result.

CLI (uses existing private `~/.config/agentive/agent.json`):

```sh
python3 scripts/calendar-event.py list --account ACCOUNT_UUID
python3 scripts/calendar-event.py get --account ACCOUNT_UUID --calendar primary --event EVENT_ID
python3 scripts/calendar-event.py write --input event.json --key stable-operation-key
```
