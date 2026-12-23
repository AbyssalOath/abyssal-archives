// The site's only script. Browsers offer passkeys to scripts alone, so this
// file is loaded on pages that show a passkey prompt and nowhere else (see
// views::render_passkey_prompt). It makes no requests: it hands the server's
// challenge to the browser or password manager and submits the answer with
// the page's own form.
"use strict";

(() => {
  const form = document.querySelector("form[data-passkey]");
  if (!form) return;
  const button = form.querySelector("button");
  const status = form.querySelector("[data-passkey-status]");
  const say = (text) => {
    status.textContent = text;
  };

  const decode = (text) => {
    const raw = atob(text.replace(/-/g, "+").replace(/_/g, "/"));
    return Uint8Array.from(raw, (c) => c.charCodeAt(0));
  };
  const encode = (buffer) =>
    btoa(Array.from(new Uint8Array(buffer), (b) => String.fromCharCode(b)).join(""))
      .replace(/\+/g, "-")
      .replace(/\//g, "_")
      .replace(/=+$/, "");
  const withBytes = (list) => (list || []).map((c) => ({ ...c, id: decode(c.id) }));

  const create = async (options) => {
    const made = await navigator.credentials.create({
      publicKey: {
        ...options,
        challenge: decode(options.challenge),
        user: { ...options.user, id: decode(options.user.id) },
        excludeCredentials: withBytes(options.excludeCredentials),
      },
    });
    return [made, {
      attestationObject: encode(made.response.attestationObject),
      clientDataJSON: encode(made.response.clientDataJSON),
    }];
  };

  const get = async (options) => {
    const used = await navigator.credentials.get({
      publicKey: {
        ...options,
        challenge: decode(options.challenge),
        allowCredentials: withBytes(options.allowCredentials),
      },
    });
    const { authenticatorData, clientDataJSON, signature, userHandle } = used.response;
    return [used, {
      authenticatorData: encode(authenticatorData),
      clientDataJSON: encode(clientDataJSON),
      signature: encode(signature),
      userHandle: userHandle ? encode(userHandle) : null,
    }];
  };

  if (!window.PublicKeyCredential || !navigator.credentials) {
    say("This browser does not offer passkeys here. They need HTTPS and a current browser.");
    return;
  }
  button.hidden = false;

  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    button.disabled = true;
    say("Follow the prompt of your browser or password manager.");
    try {
      const options = JSON.parse(form.dataset.options).publicKey;
      const run = form.dataset.passkey === "create" ? create : get;
      const [credential, response] = await run(options);
      form.elements.credential.value = JSON.stringify({
        id: credential.id,
        rawId: encode(credential.rawId),
        type: credential.type,
        response,
      });
      form.submit();
    } catch (error) {
      button.disabled = false;
      const reasons = {
        NotAllowedError: "Cancelled or timed out. You can try again.",
        InvalidStateError: "This device or password manager already has a passkey for this account.",
        SecurityError: "Passkeys only work at this site's public address.",
      };
      say(reasons[error.name] || "The passkey prompt failed: " + error.message);
    }
  });
})();
