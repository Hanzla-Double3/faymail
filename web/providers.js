// Sending provider and delivery report forms. Tenant admins use them in
// self-hosted mode; in hosted mode only the operator console does.
import { badge, field, form, h, section } from "./ui.js";

export const providerName = (relay) => relay.provider === "ses" ? `Amazon SES in ${relay.region}` : "Resend";

/** The provider form. `save` takes the request body. */
export function providerSection(relay, intro, save) {
  const ses = h("div", { class: "space-y-4" },
    field({ label: "AWS region", name: "region", placeholder: "us-east-1", value: relay?.region ?? "", spellcheck: "false" }),
    field({ label: "SMTP username", name: "username", autocomplete: "off", spellcheck: "false", hint: "From SES SMTP credentials, not an IAM access key." }),
    field({ label: "Configuration set (optional)", name: "set", value: relay?.configuration_set ?? "", maxlength: "64", pattern: "[A-Za-z0-9_\\-]+", autocomplete: "off", spellcheck: "false",
      hint: "SES applies it to FayMail's messages only. Leave it empty to use your identity's default." }));
  ses.hidden = relay?.provider !== "ses";
  const provider = field({ label: "Provider", name: "provider", value: relay?.provider ?? "resend", options: [["resend", "Resend"], ["ses", "Amazon SES"]],
    onchange: (e) => { ses.hidden = e.target.value !== "ses"; } });
  return section("Provider", intro,
    form({ action: "Save provider", fields: [provider, ses,
      field({ label: "API key or SMTP password", name: "password", type: "password", required: true, autocomplete: "off", hint: "Stored encrypted and never shown again." })],
    save: ({ provider, region, username, set, password }) => save(provider === "ses"
      ? { provider, region: region.trim(), username: username.trim(), password, ...(set.trim() && { configuration_set: set.trim() }) }
      : { provider, password }) }));
}

/** Where the provider sends delivery reports for one tenant. `save` takes the request body. */
export function reportsSection(callbacks, tenantId, save) {
  const hooks = new Map(callbacks.map((c) => [c.provider, c]));
  const register = (name) => h("p", { class: "code" }, `${location.origin}/v1/callbacks/${name}/${tenantId}`);
  return section("Delivery reports", "Reports show whether mail was delivered, bounced or marked as spam. Register the address with the provider over HTTPS.",
    h("div", { class: "grid gap-10 lg:grid-cols-2" },
      h("div", { class: "space-y-4" }, h("h3", {}, "Resend ", hooks.has("resend") && badge("Set up", "good")), register("resend"),
        form({ action: "Save secret", fields: [field({ label: "Webhook signing secret", name: "s", type: "password", required: true, autocomplete: "off", placeholder: "whsec_…" })],
          save: ({ s }) => save({ provider: "resend", signing_secret: s.trim() }, "Signing secret saved") })),
      h("div", { class: "space-y-4" }, h("h3", {}, "Amazon SES ", hooks.has("ses") && badge("Set up", "good")), register("ses"),
        form({ action: "Save topic", fields: [field({ label: "SNS topic ARN", name: "arn", required: true, value: hooks.get("ses")?.topic_arn ?? "", placeholder: "arn:aws:sns:us-east-1:123456789012:faymail", spellcheck: "false",
          hint: "Set the topic's SignatureVersion to 2." })],
        save: ({ arn }) => save({ provider: "ses", topic_arn: arn.trim() }, "Topic saved") }))));
}
