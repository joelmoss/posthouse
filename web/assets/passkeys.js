// Passkeys on posthouse.email: adding one, and signing in with one.
//
// A page marks its passkey area with data-passkey="add" or "sign-in", with a
// [data-passkey-start] button and a [data-passkey-status] line inside or
// beside it. The browser does the WebAuthn work; the server's answers are
// in WebAuthn's JSON form, so no byte handling is needed here.

const supported =
  window.PublicKeyCredential &&
  typeof PublicKeyCredential.parseCreationOptionsFromJSON === "function" &&
  typeof PublicKeyCredential.parseRequestOptionsFromJSON === "function";

async function send(path, body) {
  const response = await fetch(path, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
    credentials: "same-origin",
  });
  let answer = null;
  if (response.status !== 204) {
    answer = await response.json().catch(() => null);
  }
  return { response, answer };
}

function messageFor(response, answer, fallback) {
  if (answer && answer.message) return answer.message;
  if (response.status === 429) return "Too many tries. Wait a few minutes, then try again.";
  if (response.status === 403) return "That request came from somewhere else. Reload the page and try again.";
  return fallback;
}

// The browser's own reasons a passkey request ended, in plain words.
function browserMessage(error, fallback) {
  switch (error && error.name) {
    case "NotAllowedError":
      return "The passkey request was cancelled or timed out. You can try again.";
    case "InvalidStateError":
      return "This device already has a passkey for your Posthouse sign-in.";
    case "SecurityError":
      return "This page's address doesn't match its passkeys. Open posthouse.email directly and try again.";
    default:
      return fallback;
  }
}

async function addPasskey(next) {
  const begun = await send("/passkeys/begin", {});
  if (begun.response.status === 401) {
    window.location.assign("/sign-in");
    return null;
  }
  if (!begun.response.ok) {
    throw new Error(messageFor(begun.response, begun.answer, "We couldn't start adding a passkey. Try again."));
  }
  const publicKey = PublicKeyCredential.parseCreationOptionsFromJSON(begun.answer.public_key);
  let credential;
  try {
    credential = await navigator.credentials.create({ publicKey });
  } catch (error) {
    throw new Error(browserMessage(error, "Your device couldn't make a passkey. Try again."));
  }
  const finished = await send("/passkeys/finish", {
    challenge_id: begun.answer.challenge_id,
    credential: credential.toJSON(),
  });
  if (!finished.response.ok) {
    throw new Error(messageFor(finished.response, finished.answer, "We couldn't save that passkey. Try again."));
  }
  return { message: "Passkey added. Taking you on…", next };
}

async function signIn() {
  const begun = await send("/sign-in/passkey/begin", {});
  if (!begun.response.ok) {
    throw new Error(messageFor(begun.response, begun.answer, "We couldn't start a passkey sign-in. Try again."));
  }
  const options = begun.answer.public_key;
  const publicKey = PublicKeyCredential.parseRequestOptionsFromJSON({
    challenge: options.challenge,
    rpId: options.rp_id,
    timeout: options.timeout_ms,
    userVerification: options.user_verification,
    allowCredentials: [],
  });
  let credential;
  try {
    credential = await navigator.credentials.get({ publicKey });
  } catch (error) {
    throw new Error(browserMessage(error, "Your device couldn't use a passkey. Try again."));
  }
  const answer = credential.toJSON();
  const finished = await send("/sign-in/passkey/finish", {
    challenge_id: begun.answer.challenge_id,
    credential: {
      id: answer.id,
      client_data_json: answer.response.clientDataJSON,
      authenticator_data: answer.response.authenticatorData,
      signature: answer.response.signature,
      user_handle: answer.response.userHandle,
    },
  });
  if (!finished.response.ok) {
    throw new Error(messageFor(finished.response, finished.answer, "That passkey didn't sign you in. Try again."));
  }
  return { message: "Signed in. Taking you on…", next: "/" };
}

function setUp(area) {
  const mode = area.dataset.passkey;
  const button = area.querySelector("[data-passkey-start]");
  const status =
    area.querySelector("[data-passkey-status]") ||
    area.parentElement.querySelector("[data-passkey-status]");
  if (!button || !status) return;

  const show = (text, kind) => {
    status.textContent = text;
    status.classList.toggle("ok", kind === "ok");
    status.classList.toggle("failed", kind === "failed");
  };

  if (!supported) {
    button.disabled = true;
    show(
      mode === "add"
        ? "This browser can't add passkeys. Try Safari or Chrome, or skip this for now."
        : "This browser can't use passkeys. Sign in with your password instead.",
      "failed",
    );
    return;
  }

  button.addEventListener("click", async () => {
    button.disabled = true;
    show("Waiting for your passkey…");
    try {
      const done = mode === "add" ? await addPasskey(area.dataset.next || "/") : await signIn();
      if (!done) return;
      show(done.message, "ok");
      window.location.assign(done.next);
    } catch (error) {
      show(error.message, "failed");
      button.disabled = false;
    }
  });
}

document.querySelectorAll("[data-passkey]").forEach(setUp);
