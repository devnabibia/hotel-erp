# Card payments for the Hotel & Restaurant ERP: integration brief

**For:** Dennis Nangendo, or whoever supplies the card payment service.
**Status update:** the ERP side is built and tested, and a working **Paystack** adapter is
included (Paystack is live in Kenya with cards in KES). For Paystack nothing more is needed
except test keys and the dashboard webhook setting (see `README.md`). For **any other
provider**, only four small functions in `src/main.rs` need a new match arm: `card_create`,
`card_confirmed`, `card_sig_ok` and `card_event`. Sections 3 and 6 below list what is needed to
write them.

**Purpose:** everything needed to connect card payments to the ERP, so the work can start without back-and-forth.

## 1. What exists today

The ERP is a Rust program (Axum + SQLite) with a web page. Payments are recorded in one
ledger (`payments` table) through one function, `record_payment`. Methods are `cash`, `card`
and `mpesa`.

- **M-Pesa is live-capable:** the ERP sends a phone prompt, Safaricom calls back, the payment
  is recorded automatically and the booking or order updates.
- **Card is manual only:** staff type the amount and the receipt number from a separate card
  machine. Nothing is charged by the ERP.

The goal is for card to work like M-Pesa: the ERP starts a payment, the provider confirms it,
and the ERP records it with no typing.

## 2. How it should work

Card numbers must **never** touch the ERP server (that would bring heavy PCI-DSS obligations).
Use the provider's **hosted checkout page** or **payment link**.

1. Staff press "Pay by card" on a booking or order. The ERP calls the provider's API with the
   amount (KES), an internal reference (for example `BK12` or `OR45`) and a webhook URL.
2. The provider returns a checkout URL. The ERP shows it (link, QR code or send by SMS/email)
   and stores a `card_requests` row with status `pending`.
3. The guest pays on the provider's page.
4. The provider calls the ERP's webhook, `POST /card/callback/<secret>`.
5. The ERP checks the webhook is genuine (signature, plus a server-side status lookup with
   the provider), then records the payment with the provider's transaction ID as the reference.

Safeguards, the same as the M-Pesa code:
- The secret in the webhook URL, plus the provider's signature, if one exists.
- Accept only requests the ERP created, and use the amount the ERP stored, never the
  amount in the webhook.
- Replayed webhooks must not pay twice.
- Confirm the final status by asking the provider's API, not only by trusting the webhook.

## 3. What the provider must supply (please answer all)

| # | Question | Why it matters |
|---|---|---|
| 1 | Company / product name and website | To choose the right API |
| 2 | Link to the developer / API documentation | The integration is written from it |
| 3 | Does it support **KES** (Kenyan shillings) and Kenyan-issued Visa/Mastercard? | Basic requirement |
| 4 | Is there a **hosted checkout** or **payment link** API? | Keeps card data off our server |
| 5 | **Sandbox** (test) credentials and test card numbers | Needed to test without real money |
| 6 | Webhook / IPN support: sample payload and how to verify it (signature header, algorithm, key) | Automatic recording |
| 7 | An API to **look up a transaction's status** by ID or reference | Double-checking webhooks |
| 8 | Fees, settlement time, minimum and maximum amounts | Business decision |
| 9 | **Refund** API (full and partial) | Staff will need refunds |
| 10 | IP addresses the webhooks come from (if fixed) | Optional extra filter |
| 11 | Does the same account also offer M-Pesa or other methods? | May replace the separate M-Pesa setup |
| 12 | Live-account requirements (business documents, approval time) | Planning the go-live date |

**Handle secrets safely:** send only **sandbox** keys while building. Do not paste live
secret keys into emails or chats; they go straight into the server's `.env` file.

## 4. What will be built once the answers arrive

All of it follows the M-Pesa code already in `src/main.rs`.

- **Database:** a `card_requests` table (provider reference, booking/order, amount, status,
  transaction ID, timestamps).
- **Settings (`.env`):** `CARD_API_BASE`, `CARD_API_KEY` (plus the provider's other
  secrets), `CARD_WEBHOOK_SECRET`, `CARD_CALLBACK_URL`.
- **Endpoints:**
  - `POST /card/checkout` `{booking_id or order_id, amount_cents}` returns `{checkout_url}`.
    Front desk and waiters may use it.
  - `POST /card/callback/:secret` is public, for the provider only.
  - `GET /card/requests` lists requests and their status.
  - Optionally `POST /card/refund` for admins.
- **Web page:** a "Pay by card" form on the Card tab, and a link to open or copy.
- **Tests:** a local mock of the provider, as was done for M-Pesa: successful payment,
  failed payment, replayed webhook, wrong secret, amount tampering, permissions.
- **Docs:** `API.md`, `README.md`, `DEPLOY.md` and `.env.example` updated.

## 5. Go-live checklist

- [ ] Sandbox end-to-end test passes (checkout, webhook, invoice shows the payment).
- [ ] The ERP is on a public **HTTPS** address (the webhook cannot reach `localhost`).
- [ ] Live credentials placed in `.env` only on the server.
- [ ] One small real payment made and confirmed, then refunded.
- [ ] Staff know cash and manual receipt entry still work if the provider is down.

## 6. What to send back

1. The provider's **company name** (for example, a gateway such as Pesapal, Flutterwave,
   DPO or Paystack, or whichever Dennis represents).
2. The **documentation link**.
3. **Sandbox** credentials, entered into the server settings, not posted in public.
4. One **sample webhook payload**.

With those four items the integration can be built and tested in one pass.
