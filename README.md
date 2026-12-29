# Hotel & Restaurant ERP (Rust)

Axum + SQLite. One binary, one `erp.db` file, built-in web UI.

## Live website

[Open Hotel ERP](https://hotel-erp-production-1809f768.up.railway.app)

## Run
    cargo run            # needs a recent stable Rust (rustup update)
    cargo test           # 3 end-to-end tests on an in-memory database

Open http://localhost:3000. Sign in with a user name and password, or paste an
API key. Set the admin password on start:

    ADMIN_PASSWORD='a-long-passphrase' cargo run   # then sign in as: admin

On first start an admin API key is also printed (set your own with `ADMIN_KEY`).
Every API call needs an `x-api-key` header carrying either an API key or a
session token from `POST /login` (valid 12 hours). Passwords are hashed with
Argon2 and need at least 8 characters.

## Roles
| Role         | Can use                                              |
|--------------|------------------------------------------------------|
| admin        | everything (users, inventory, staff, shifts, payroll, reports) |
| front_desk   | rooms, guests, bookings, dashboard, payments         |
| waiter       | orders, payments, read-only menu                     |
| housekeeping | housekeeping tasks, read-only rooms                  |
| kitchen      | kitchen screen only                                  |

## M-Pesa (Safaricom Daraja STK push)
Set these before `cargo run` (values come from your Daraja app on
developer.safaricom.co.ke; use the sandbox first):

    MPESA_KEY, MPESA_SECRET        consumer key and secret
    MPESA_SHORTCODE, MPESA_PASSKEY paybill/till shortcode and its passkey
    MPESA_CALLBACK_URL             public HTTPS address of this server
    MPESA_CALLBACK_SECRET          long random string, becomes part of the callback URL
    MPESA_BASE                     optional, defaults to the sandbox;
                                   production is https://api.safaricom.co.ke

`POST /mpesa/stk` (or the Mpesa tab) sends the PIN prompt. The payment is
recorded only when Safaricom's callback confirms it, using the amount we
requested, and a replayed callback cannot pay twice. Amounts must be whole
shillings (a multiple of 100 cents). Safaricom must be able to reach
`MPESA_CALLBACK_URL` over the internet.

Login is locked for 15 minutes after 5 failed attempts for that user name;
an admin API key still works during a lockout.

## Deploy with HTTPS (Docker)
1. Point a domain name at your server and install Docker.
2. `cp .env.example .env` and fill in `DOMAIN`, `ADMIN_PASSWORD`, `ADMIN_KEY`
   (and the M-Pesa values when ready).
3. `docker compose up -d --build` - Caddy gets the HTTPS certificate
   automatically and forwards to the app. Data lives in the `erp-data` volume.

## Invoices and receipts
Set `HOTEL_NAME` and `VAT_PCT` (for example 16) before starting. Prices are
treated as VAT-inclusive, and invoices show the VAT contained in the total.
Leave `VAT_PCT` unset for no VAT line. In the web page, use **Print invoice**
on the Bookings tab or **Print receipt** on the Orders tab (allow pop-ups).
Confirm the right rate and wording for your business with your accountant or KRA.

## Phones and tablets
The web page works on a phone. After sign-in each person sees only the tabs for their role
(waiters: Quick order, Kitchen, Orders, Menu, Payments; kitchen: Kitchen only; front desk: Today, Chart, Availability, Rooms,
Guests, Bookings, Payments, M-Pesa, Card; housekeeping: Housekeeping, Rooms; admins: everything).
Tabs are a convenience; the server enforces the real permissions.

**Quick order (waiters):** enter a table number, or a room's booking id to charge it to the
room, tap dishes to add them, then **Paid in cash** (walk-ins) or **Print receipt**. Stock is
deducted as dishes are added. **Remove** takes a wrongly added dish off the order and puts its
stock back, but only until the kitchen has started the order; after that the food is made, so
a manager has to handle it. Every removal is in the audit log.

**Kitchen screen:** shows open orders from the last 12 hours (table or room, dishes and
quantities), refreshing every 10 seconds. Tap Start, then Ready, then Served. Adding a dish to a
ticket that was already marked ready or served puts it back to "new" so the kitchen sees it.
Give the cook the `kitchen` role (Users tab) so that is all they can open.

## Today (front desk)
The **Today** tab lists arrivals, departures, overdue departures (still
checked in after their checkout date), late arrivals (reserved but never
checked in), who is in house, and how many rooms are waiting to be cleaned.
It uses your browser's local date, so it is right around midnight.

## Guest profiles
In the **Guests** tab, search by name, phone or email, then **View profile**: contact details and
notes (editable), stays, nights, charged, paid, balance due, and every booking with its invoice.
Front desk and admin can use it. Totals use each room's current rate, as invoices do.

## Room chart
The **Chart** tab shows every room against the next 14 days (change the dates
and press Show, up to 62 days). Amber = reserved, green = checked in,
grey = checked out. Hover a shaded cell for guest and dates. The checkout day
shows as free because the room can be sold again that night. Front desk and
admin can use it.

## Expenses (admin)
Record costs such as utilities, laundry, repairs, supplies and transport. Each entry stores a category, description, amount, date and payment method. Expenses are included in revenue reports as total expenses and net after expenses, and can be exported as CSV.

## Reports and exports (admin)
- **Reports tab -> Sales and occupancy:** pick `from` (included) and `to`
  (excluded), e.g. 2026-12-01 to 2027-01-01 for December. Shows room nights
  sold, occupancy %, room and restaurant revenue, and money collected by
  cash / card / M-Pesa. Room revenue counts each night in the period, so a stay
  that crosses a month end is split correctly.
- **Export tab:** CSV downloads (bookings, payments, orders, guests, menu,
  stock, M-Pesa requests, payslips, expenses, audit log) for your accountant. Text that
  starts with `=`, `+`, `-` or `@` is prefixed with `'` so spreadsheets don't
  run it as a formula.

## Card payments (Paystack)
Guests pay on **Paystack's hosted checkout** (Visa, Mastercard, Amex, in KES), so card numbers
never reach this server. `POST /card/checkout` (Card tab) returns a payment link; staff open or
send it to the guest. Paystack then calls `POST /card/callback/<CARD_CALLBACK_SECRET>`.

Setup, using Paystack's **test** keys first:
1. Create a Paystack Kenya account and copy the secret key (`sk_test_...`).
2. Put `CARD_PROVIDER=paystack`, `CARD_API_KEY`, `CARD_CALLBACK_SECRET`, `CARD_CALLBACK_URL`
   and `CARD_FALLBACK_EMAIL` in `.env` (see `.env.example`).
3. In the Paystack dashboard (Settings, API Keys & Webhooks) set the webhook URL to
   `https://YOUR-DOMAIN/card/callback/<your CARD_CALLBACK_SECRET>`.
4. Make a test payment with a Paystack test card and confirm it appears on the invoice.
5. Only then switch to the live key.

Safeguards: the webhook is accepted only with the secret URL **and** a valid
`x-paystack-signature` (HMAC-SHA512 of the body, keyed with your secret key); only for requests
this ERP created; only after the ERP asks Paystack to verify the transaction (status, amount and
KES currency must all match). The amount comes from the ERP's own record, and replays cannot pay
twice. Paystack needs a customer email: the guest's, or `CARD_FALLBACK_EMAIL`.

Other providers: the provider-specific code is four small functions in `src/main.rs`
(`card_create`, `card_confirmed`, `card_sig_ok`, `card_event`); see `CARD_PAYMENTS_BRIEF.md`.
`CARD_PROVIDER=mock` is for automated tests only.

## Backups and audit
- The database is backed up on start and every 24 hours into `backups/`
  (newest 14 kept). `POST /admin/backup` (Backup tab) makes one on demand.
  Copy the `backups/` folder off the server regularly: a backup on the same
  disk does not protect you from losing the disk.
- Restore: stop the app, replace `erp.db` with a backup file, start again.
- `GET /audit` (admin) lists the last 200 changes: who, what, and whether it succeeded.

## Development
    make run        # start on :3000        make test     # 8 end-to-end tests
    make seed       # demo rooms, menu, stock, staff, one booking (safe to repeat)

- `GET /health` needs no key; use it for uptime monitoring.
- Full endpoint list with bodies and roles: `API.md`. CI (`.github/workflows/ci.yml`)
  runs the tests on every push.
- Layout: everything is in `src/main.rs` (schema, handlers, tests at the bottom)
  plus the web page `src/ui.html`. To add an endpoint: write a handler returning
  `Res`, register it in `main()`, add its path prefix to the role lists in `auth`
  if non-admins need it, and add a test next to the others (they call handlers
  directly against an in-memory database).
- `TZ_OFFSET_HOURS=3` makes report and Today dates follow Kenya time.

## Notes
- Money is integer cents; dates are YYYY-MM-DD.
- Cash and card payments are a ledger of money already collected. Only
  M-Pesa has a live connection; card gateways are not connected.
- Back up by copying `erp.db`.
