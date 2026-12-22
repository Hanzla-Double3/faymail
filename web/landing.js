// The public pages are complete without this file. It sends the sign-up form.
// Dashboard links from before the product page moved the app to /app.
if (location.hash.startsWith("#/")) location.replace("/app" + location.hash);

const $ = (selector) => document.querySelector(selector);

async function submit(event) {
  event.preventDefault();
  const form = event.currentTarget;
  const input = $("#email");
  const error = $("[data-error]");
  const button = $("[data-cta]");
  const email = input.value.trim();
  error.hidden = true;
  input.removeAttribute("aria-invalid");
  if (!input.checkValidity() || !email.includes(".")) {
    error.textContent = "Enter the email address you want to sign up with.";
    error.hidden = false;
    input.setAttribute("aria-invalid", "true");
    input.focus();
    return;
  }
  button.disabled = true;
  try {
    const res = await fetch("/v1/signup", {
      method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ email }),
    });
    if (res.status === 202) {
      form.hidden = true;
      $("[data-sent-to]").textContent = email;
      const sent = $("#sent");
      sent.hidden = false;
      sent.focus();
      return;
    }
    const code = (await res.json().catch(() => ({}))).error;
    error.textContent = {
      invalid_request: "That does not look like an email address.",
      signups_closed: "Sign-ups are closed right now.",
      too_many_links: "Too many links were requested. Try again in an hour.",
      system_mail_unavailable: "We cannot send email right now. Try again later.",
    }[code] ?? "Something went wrong. Try again.";
    error.hidden = false;
  } catch {
    error.textContent = "Could not reach the server. Check your connection and try again.";
    error.hidden = false;
  } finally {
    button.disabled = false;
  }
}

$("#signup")?.addEventListener("submit", submit);
