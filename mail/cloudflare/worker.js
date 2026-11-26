// Orvyn Mail inbound on Cloudflare Email Routing: every message Cloudflare receives for the mail
// domain is posted, raw, to the Orvyn API, which checks DKIM and DMARC and stores it for the agent.
//
// Setup (see ../README.md, "Hosted by the API"): Email Routing on for orvyn.cash, a catch-all rule
// "Send to a Worker" → this worker, and two settings on it:
//   ORVYN_MAIL_WEBHOOK   https://api.orvyn.cash/api/mail/webhook
//   MAIL_WEBHOOK_SECRET  the same value as the API's (a secret: `wrangler secret put`)

export default {
  async email(message, env) {
    const raw = await new Response(message.raw).arrayBuffer();
    let res;
    try {
      res = await fetch(env.ORVYN_MAIL_WEBHOOK, {
        method: "POST",
        headers: {
          authorization: `Bearer ${env.MAIL_WEBHOOK_SECRET}`,
          "content-type": "message/rfc822",
          "x-mail-from": message.from,
          "x-mail-to": message.to,
        },
        body: raw,
      });
    } catch (e) {
      // Orvyn unreachable: fail, so the sending server keeps the message and tries again.
      throw new Error(`Orvyn Mail is unreachable: ${e}`);
    }
    if (res.status === 422) {
      // No such address, or a message Orvyn won't take: the sender gets a bounce.
      message.setReject("5.1.1 Recipient rejected");
      return;
    }
    if (!res.ok) throw new Error(`Orvyn Mail answered ${res.status}; try again later`);
  },
};
