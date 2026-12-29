# API reference

Base URL `http://localhost:3000`. Bodies and responses are JSON. Money is integer
cents (KES 5,000 = `500000`). Dates are `YYYY-MM-DD`. Send `x-api-key: <API key or
session token>` on every call except the public ones.

Errors look like `{"error":"..."}` with a matching status: 400 bad input, 401 no/invalid
key, 403 role not allowed, 404 not found, 409 conflict (duplicate, overlap, no stock),
429 too many login attempts, 502/503 M-Pesa problems.

**Roles:** `admin` everything. `front_desk` rooms, guests, bookings, availability,
chart, today, dashboard, payments, mpesa, card. `waiter` orders, payments, mpesa, card, read menu.
`housekeeping` housekeeping tasks, read rooms.

## Public (no key)
| Call | Purpose |
|---|---|
| `GET /` | Web interface |
| `GET /health` | `{"status":"ok","database":true}` for uptime monitors |
| `GET /me` (key required, any role) | `{"name","role"}`; the web page uses it to show each person only their tabs |
| `POST /login` `{"name","password"}` | Returns `{"token","role"}`, valid 12 hours |
| `POST /mpesa/callback/:secret` | Called by Safaricom only |
| `POST /card/callback/:secret` | Called by the card provider only. Paystack: header `x-paystack-signature` = hex HMAC-SHA512 of the raw body keyed with the secret key; only `charge.success` is acted on |

## Rooms and stays
| Call | Body / query | Notes |
|---|---|---|
| `POST /rooms` | `{"number","kind","rate_cents"}` | |
| `GET /rooms` | | |
| `POST /rooms/:id/ready` | | cleaning -> available |
| `GET /availability` | `?from=&to=` | rooms free for those nights |
| `GET /chart` | `?from=&to=` | rooms + bookings, max 62 days |
| `GET /today` | `?date=` (optional) | arrivals, departures, overdue, in house |
| `POST /guests` | `{"name","phone?","email?"}` | |
| `GET /guests` | | |
| `GET /guests/:id` | | profile, totals and every booking; totals count checked-in and checked-out stays |
| `POST /guests/:id` | `{"name","phone?","email?","notes?"}` | replaces all four fields |
| `POST /bookings` | `{"guest_id","room_id","check_in","check_out"}` | 409 if the room is taken |
| `GET /bookings` | | |
| `POST /bookings/:id/checkin` | | reserved -> checked in |
| `POST /bookings/:id/checkout` | | creates a housekeeping task |
| `POST /bookings/:id/cancel` | | reserved only |
| `GET /bookings/:id/invoice` | | nights, restaurant items, VAT, paid, balance |

## Restaurant and stock
| Call | Body | Notes |
|---|---|---|
| `POST /menu` | `{"name","category","price_cents"}` | |
| `GET /menu` | | waiters may read |
| `POST /menu/:id/recipe` | `{"stock_item_id","qty_per_unit"}` | stock used per portion |
| `POST /orders` | `{"booking_id"}` or `{"table_no"}` | booking must be checked in |
| `GET /orders/:id` | | items, total, VAT |
| `POST /orders/:id/items` | `{"menu_item_id","qty"}` | deducts stock; 409 if short |
| `POST /orders/:id/pay` | | walk-in orders only |
| `POST /orders/:id/items/:item_id/void` | | removes a line and returns its stock; 409 once the kitchen has started the order (ask a manager). Recorded in the audit log |
| `GET /kitchen` | | open orders from the last 12 hours with their items and status (new, preparing, ready) |
| `POST /kitchen/:order_id/:status` | | `preparing`, `ready` or `served` |
| `POST /inventory` | `{"name","unit","qty","reorder_level"}` | |
| `GET /inventory` | | `low` flag at/below reorder level |
| `POST /inventory/:id/restock` | `{"qty"}` | |

## Payments and M-Pesa
| Call | Body | Notes |
|---|---|---|
| `POST /payments` | `{"booking_id" or "order_id","amount_cents","method","reference?"}` | method `cash`, `card`, `mpesa`; card/mpesa need a reference |
| `GET /payments` | | |
| `POST /mpesa/stk` | `{"booking_id" or "order_id","phone","amount_cents"}` | amount a multiple of 100; payment recorded when Safaricom confirms |
| `GET /mpesa/requests` | | pending / paid / failed |
| `POST /card/checkout` | `{"booking_id" or "order_id","amount_cents"}` | returns `{provider_ref,checkout_url}`; the guest pays on the provider's page; 503 if not configured, 501 if the provider has no adapter |
| `GET /card/requests` | | pending / paid / failed |

## Housekeeping, staff, payroll
| Call | Body |
|---|---|
| `GET /housekeeping` | |
| `POST /housekeeping/:id/assign` | `{"staff_id"}` |
| `POST /housekeeping/:id/done` | frees the room |
| `POST /staff`, `GET /staff` | `{"name","role","phone?"}` |
| `POST /shifts`, `GET /shifts` | `{"staff_id","day","start","end"}` |
| `POST /payroll/salary` | `{"staff_id","monthly_cents"}` |
| `POST /payroll/run` | `{"month":"2026-12","deduction_pct?"}` (never duplicates) |
| `GET /payroll` | payslips |

## Admin
| Call | Notes |
|---|---|
| `POST /users` `{"name","role","password?"}`, `GET /users` | roles: admin, front_desk, waiter, housekeeping; returns an API key |
| `POST /users/:id/password` `{"password"}` | also signs that user out everywhere |
| `GET /dashboard` | counts (front desk may read) |
| `GET /reports/revenue` | all-time totals, top items, low stock and expenses |
| `GET /reports/summary?from=&to=` | occupancy, revenue, collected by method (`to` excluded) |
| `GET /export/:name` | CSV: bookings, payments, orders, guests, menu_items, stock_items, mpesa_requests, payslips, audit_log |
| `GET /expenses`, `POST /expenses` | Record and list expenses. Body: `{"category","description","amount_cents","expense_date?","payment_method?"}`. Methods: cash, mpesa, card, bank_transfer. |
| `GET /audit` | last 200 changes |
| `POST /admin/backup` | snapshot into `backups/` |

## Example
    TOKEN=$(curl -s localhost:3000/login -H 'content-type: application/json' \
      -d '{"name":"admin","password":"..."}' | jq -r .token)
    curl -s localhost:3000/availability?from=2026-12-24\&to=2026-12-27 -H "x-api-key: $TOKEN"

## Rooms, stay changes and purchasing
| Endpoint | Body | Notes |
|---|---|---|
| `POST /rooms/:id` | `{"number","kind","rate_cents"}` | admin only; existing bookings keep their rate |
| `POST /bookings/:id/change` | `{"room_id?","check_out?"}` | extend, shorten or move; keeps the booked rate |
| `GET`/`POST /suppliers` | `{"name","phone?"}` | admin only |
| `GET`/`POST /purchases` | `{"supplier_id","stock_item_id","qty","cost_cents"}` | admin only |
| `POST /purchases/:id/receive` or `/cancel` | | receiving adds stock and records a `supplies` expense |
| `GET`/`POST /rates` | `{"name","percent","start_date","end_date","weekends_only?"}` | admin only; prices new bookings and added nights |
| `POST /rates/:id/delete` | | admin only |
| `GET`/`POST /refunds` | `{"booking_id" or "order_id","amount_cents","method","reason","reference?"}` | admin only; records money returned |
| `GET /reports/cashup?date=` | | admin only |
| `POST /users/:id/active` | `{"active":0 or 1}` | admin only; 0 blocks sign-in and API key |
| `POST /users/:id/key` | | admin only; replaces the user's API key |

Only admins can add or edit rooms. Waiters can record payments but cannot list them.
M-Pesa success callbacks are confirmed with Safaricom's STK query before being recorded.
