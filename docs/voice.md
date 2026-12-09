# Voice and copy

Testlab's users are engineers and testers. Write like a confident admin console (Linear, Vercel, Tailscale, GitHub settings): short, exact, no hand-holding. This overrides the softer tone in the design system's "Voice & copy" page.

- **Say what happens, not who it's for.** No "teammate(s)", "for you", "for them", "simply", "don't worry", "you'll". Use "people", "members", "anyone", "admins", or no subject at all.
- **Name infrastructure only when the user must act on it.** Tailscale, labd, libvirt and file paths appear in sign-in failures, errors with a fix, Help/setup docs and `labctl`, never in everyday UI.
- **Labels and buttons:** sentence case, verb first, as short as possible ("Take snapshot", "Share", "Clear search").
- **Help under a field:** one short line, or none if the label says it. No "e.g." walls. Explain placeholders only when the field is a command template.
- **Empty states:** one line: what's missing, plus the action.
- **Errors:** what happened, then what to do. Keep actionable commands verbatim (`sudo mount /srv/labstore`, `labctl doctor`).
- **Don't narrate Testlab.** "Installed after setup", not "Testlab installs it for you after setup".
- **Accessibility text** (aria labels, sr-only, live regions) follows the same rules but must keep its full meaning.

| Before | After |
|---|---|
| Teammates can open and use this machine. | Anyone can open and use it. |
| Admin, signed in with Tailscale | Admin |
| Testlab doesn't know who you are yet. Testlab signs you in through Tailscale, the private network your team uses… | Couldn't identify you. Open Testlab from a device on the tailnet, using the address your admin gave you. |
| No profiles yet. Create one so teammates can get the agent installed for them. | No profiles yet. Create one to install the agent on new machines. |
| Says which ControlUp tenant it reports to. Pick the one your team uses unless someone asked for another. | Sets the ControlUp tenant it reports to. |
| Testlab didn't create this machine, so it won't delete it | Imported machines can't be deleted from Testlab |
