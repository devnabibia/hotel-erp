# Deployment checklist

## 1. Before you start
- [ ] A server (any small Linux VPS) with Docker installed.
- [ ] A domain name, e.g. erp.myhotel.co.ke, with its DNS "A" record pointing at the server.
- [ ] Ports 80 and 443 open on the server's firewall. Do not expose port 3000.

## 2. Configure
1. `cp .env.example .env`
2. Edit `.env` and set:
   - [ ] `DOMAIN` - your domain.
   - [ ] `ADMIN_PASSWORD` - a long passphrase (you will sign in as `admin`).
   - [ ] `ADMIN_KEY` - a long random string (emergency access if you get locked out).
   - [ ] `HOTEL_NAME` and `VAT_PCT` - printed on invoices. Confirm the VAT rate with your accountant.
   - [ ] `TZ_OFFSET_HOURS=3` - so report dates follow Kenya time.
   - [ ] `MPESA_*` - leave blank until you are ready for step 5.
3. Never share `.env` or commit it anywhere.

## 3. Start
    docker compose up -d --build
    docker compose logs -f erp      # Ctrl+C to leave the logs

Open https://your-domain and sign in as `admin`.

## 4. First-day setup (in this order)
- [ ] **Users tab:** create a user for each person with the lowest role that works
      (front_desk, waiter, kitchen, housekeeping). Give each a password of 8+ characters.
- [ ] **Rooms tab:** add every room with its nightly rate (in cents: KES 5,000 = 500000).
- [ ] **Menu tab:** add dishes (price in cents). **Inventory tab:** add stock items,
      then **Menu -> Set recipe** to link a dish to the stock it uses.
- [ ] **Staff tab:** add staff. **Payroll tab:** set salaries.
- [ ] Make a test booking, check in, order food to the room, print the invoice, check out,
      and confirm the room appears in Housekeeping. Delete nothing; just mark test
      bookings cancelled or note them, because the audit log keeps everything.

## 5. M-Pesa (when ready)
- [ ] Create an app at developer.safaricom.co.ke and fill the `MPESA_*` values
      (keep `MPESA_BASE` on the sandbox first).
- [ ] `MPESA_CALLBACK_URL` must be your public https address.
- [ ] `docker compose up -d` again to apply, send a sandbox prompt from the Mpesa tab,
      and confirm the payment appears on the invoice.
- [ ] For real money: get production credentials from Safaricom, set
      `MPESA_BASE=https://api.safaricom.co.ke`, test with a small amount first.

## 5b. Card payments (Paystack)
- [ ] Follow the "Card payments (Paystack)" section of `README.md`: test key first, webhook URL
      `https://your-domain/card/callback/<CARD_CALLBACK_SECRET>` set in the Paystack dashboard.
- [ ] Make a test payment with a Paystack test card; confirm it shows on the invoice.
- [ ] Paystack fees for Kenya (from their pricing page when I checked): 2.9% per local card
      payment, 3.8% international. Check current fees and settlement times with Paystack.

## 6. Backups (do not skip)
- The app backs itself up daily into the `erp-data` volume (newest 14 kept).
- [ ] Copy them off the server regularly, e.g. weekly:
      `docker compose cp erp:/data/backups ./backups-copy`
- [ ] Restore: `docker compose stop erp`, replace `erp.db` in the volume with a backup
      file, `docker compose start erp`.

## 7. Daily routine
- Front desk: **Today** tab each morning; **Chart** for availability.
- Manager: **Reports -> Sales and occupancy** weekly; **Export** CSVs for your accountant;
  glance at **Audit** if something looks wrong.

## 8. Things to know
- Sessions last 12 hours. After 5 wrong passwords a user name is locked for 15 minutes.
- Report dates follow `TZ_OFFSET_HOURS` (3 for Kenya). Orders and payments are stored in
  UTC and shifted when reported; leave it unset and an order after 9 pm Kenya time
  lands on the next day.
- `GET /health` answers without a key, for uptime monitoring.
- This is a single-server system on SQLite: fine for one property, not for many.
- Card payments use Paystack. The adapter was written from Paystack's documentation and tested
  against a stand-in server, not against Paystack itself, so test with Paystack's test keys
  before going live. Paystack currently still sends the older `x-paystack-signature` header
  alongside its newer scheme; if Paystack ever drops it, webhooks will be refused until the
  ERP is updated, so watch for card payments that stay "pending".
- Using a different card provider? See `CARD_PAYMENTS_BRIEF.md`.
- Not tested in my environment: the Docker files and Safaricom's real servers.
  Test both with sandbox/test data before using live money.
