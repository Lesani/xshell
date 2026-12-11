// Every user-facing string of "Agent access" (Lesani/xshell#176, ADR-0023). Wording is the
// copy owner's table (/scratch/sprint14/copy-slice4.md), verbatim; keys marked "not in the copy
// table" were added by the implementer and are listed for copy review. The app has one locale.

export const S = {
  "access.menu.item": "Agent access…",
  "access.menu.unavailable.inProcess": "This Terminal runs in Desktop and doesn’t support Agent access.",
  "access.menu.unavailable.shell": "Agent access is only available for Terminals running an agent.",
  "access.menu.unavailable.offline": "Reconnect this Terminal’s Host to manage Agent access.",
  "access.menu.unavailable.unsupported": "Update xshell on this Host to use Agent access.",
  "access.menu.unavailable.gone": "This Terminal is no longer available.",
  "access.dialog.title": "Agent access for {tab}",
  "access.dialog.close": "Close", // not in the copy table
  "access.control.label": "Control",
  "access.control.desc": "Let this agent act as you in xshell on every Host. Control does not let it answer Permission Prompts.",
  "access.control.confirm.title": "Turn on Control?",
  "access.control.confirm.body": "This agent can see, open, name, relaunch and close Terminals on every Host. It can message any agent, read its conversation, give and remove Links, and manage devices in your Ring. Control does not let it answer Permission Prompts. Control stays on until you turn it off or close this Terminal.",
  "access.control.confirm.ok": "Turn on Control",
  "access.links.heading": "Links",
  "access.links.desc": "A Link lets this agent message the other agent, read its conversation and wait for it.",
  "access.links.empty": "This agent has no Links to other Terminals.",
  "access.links.add": "Add Link…",
  "access.link.answer.label": "May answer Permission Prompts",
  "access.link.answer.confirm.title": "Allow answers to Permission Prompts?",
  "access.link.answer.confirm.body": "The agent with this Link can approve actions in the other Terminal, including running commands, without you seeing the Permission Prompt.",
  "access.link.answer.confirm.ok": "Allow answers",
  "access.link.remove": "Remove Link",
  "access.link.by.desktop": "Given on Desktop",
  "access.link.by.mobile": "Given on Mobile",
  "access.link.by.user": "Given on the command line",
  "access.link.by.terminal": "Given by {name}",
  "access.inbound.heading": "Who may use this Terminal",
  "access.inbound.desc": "This list shows Links to this Terminal. Agents with Control can also message this agent and read its conversation.",
  "access.inbound.empty": "No other Terminals have a Link to this one.",
  "access.inbound.disabled.otherHost": "Links from another Host can’t be changed here yet.",
  "access.requests.heading": "Requests",
  "access.requests.empty": "No access requests.",
  "access.request.control": "Asks for Control",
  "access.request.link": "Asks for a Link to {target}",
  "access.request.linkHint": "Asks for a Link to “{hint}”",
  "access.request.answerPrompts": "Also asks to answer Permission Prompts",
  "access.request.reason": "Reason: {reason}",
  "access.request.at": "Asked: {time}",
  "access.request.targetMissing": "Can’t find the requested Terminal. Choose a Terminal for this Link.",
  "access.request.chosen": "Chosen Terminal: {target}", // not in the copy table
  "access.request.grant": "Give access",
  "access.request.decline": "Decline",
  "access.request.pickTarget": "Choose Terminal…",
  "access.grant.confirm.title": "Give this Link?",
  "access.grant.confirm.body.link": "{holder} can message {target}, read its conversation and wait for it. Answering Permission Prompts is not included.",
  "access.grant.confirm.body.linkAnswer": "{holder} can message {target}, read its conversation and wait for it. {holder} can also approve actions in that Terminal, including running commands, without you seeing the Permission Prompt.",
  "access.grant.confirm.body.existing": "{holder} already has a Link to {target}. Giving access leaves that Link as it is.", // not in the copy table (review finding 1)
  "access.grant.confirm.body.existingAnswer": "{holder} already has a Link to {target}. Giving access adds answering Permission Prompts: {holder} can approve actions in that Terminal, including running commands, without you seeing the Permission Prompt.", // not in the copy table (review finding 1)
  "access.grant.confirm.ok": "Give Link",
  "access.picker.title.add": "Choose a Terminal for this Link",
  "access.picker.title.grant": "Choose a Terminal for this request",
  "access.picker.search": "Search agent Terminals…",
  "access.picker.empty": "No matching agent Terminals.",
  "access.picker.cancel": "Cancel", // not in the copy table
  "access.picker.disabled.otherHost": "Links to Terminals on another Host aren’t available yet.",
  "access.picker.disabled.linked": "This agent already has a Link to this Terminal.",
  "access.picker.existing": "Already linked", // not in the copy table (review finding 1)
  "access.picker.disabled.offline": "This Host is offline.",
  "access.picker.disabled.unsupported": "Update xshell on this Host to add a Link.",
  "access.picker.unknownHost": "{id} · Unknown Host",
  "access.mark.control": "Holds Control",
  "access.mark.links": "Links: {n}",
  "access.mark.asks": "Access requests: {n}",
  "access.state.asks": "Asks for access",
  "access.sidebar.asks": "Agent access requests: {n}",
  "access.err.alreadyHeld": "This agent already has the requested access.",
  "access.err.limit": "This Terminal can’t hold more Links. Remove a Link before adding another.",
  "access.err.notAgent": "Agent access is only for agent Terminals.",
  "access.err.self": "A Terminal can’t have a Link to itself.",
  "access.err.unknownTerminal": "One of the Terminals is no longer available.",
  "access.err.requestGone": "This request is no longer pending.",
  "access.err.remote": "You can’t change Links between Hosts yet.",
  "access.err.exited": "The agent has exited.",
  "access.err.personOnly": "Only a person can make this change.",
  // Sol F1 (slice 6): macOS reads no process tree, so only the window that runs the Daemon
  // makes person-only changes. Not in the copy table (implementer's draft).
  "access.err.mainWindowOnly": "On this Mac, only the main xshell window can make this change.",
  "access.err.notConfirmed": "Couldn’t confirm the change. Check Agent access before trying again.",
  "access.err.failed": "Couldn’t change Agent access: {error}",
  "access.updateNeeded": "Check for xshell updates on Desktop and the Terminal’s Host.",
  "access.pending": "Waiting for Host confirmation…",
  // Slice 6: an agent with Control asks to remove a device from the Ring. Not in the copy table
  // yet (implementer's draft, for copy review). The device's role uses the Settings → Ring words.
  "access.request.unknown": "Asks for access this version of xshell doesn’t know. Update xshell to answer it.",
  "access.ask.ringRemove.title": "{tab} asks to remove {device}",
  "access.ask.ringRemove.device": "{name} · {role} · {key}",
  "access.ask.ringRemove.reason": "Reason: {reason}",
  "access.ask.ringRemove.expiresIn": "Expires in {time}",
  "access.ask.ringRemove.expired": "This request has expired.",
  "access.ask.ringRemove.approve": "Remove",
  "access.ask.ringRemove.decline": "Decline",
  "access.ask.ringRemove.removing": "Removing…",
  "access.ask.ringRemove.approved": "You approved this removal.",
  "access.ask.ringRemove.removed": "Removed from the Ring", // not in Sol's table (implementer's draft)
  "access.ask.ringRemove.confirm.title": "Remove “{device}” from the Ring?",
  "access.ask.ringRemove.declined": "Declined.",
  "access.ask.ringRemove.warning": "If you approve, this device loses access to your Ring at once. To add it again, pair it again.",
  "access.ask.ringRemove.err.offline": "Couldn’t reach the Relay. The device was not removed. Try again when you’re online.",
  "access.ask.ringRemove.err.conflict": "Your Ring changed at the same time. The device was not removed. Try again.",
  "access.ask.ringRemove.err.uncertain": "Couldn’t confirm the removal. Check Settings → Ring before trying again.",
  "access.ask.ringRemove.err.busy": "xshell on that Host is busy with another Ring change. Try again in a moment.",
  "access.ask.ringRemove.err.noDesktop": "The xshell app isn’t running on the agent’s Host. Open it there and try again.",
  "access.ask.ringRemove.err.noRight": "This agent no longer has Control. The device was not removed.",
  "access.ask.ringRemove.err.staleRun": "The agent’s Terminal was relaunched. The device was not removed.",
  "access.ask.ringRemove.err.changed": "The device changed after the agent asked. The device was not removed.",
  "access.ask.ringRemove.err.expired": "The time to approve this request has ended. The device was not removed.",
  "access.ask.ringRemove.err.failed": "Couldn’t remove the device: {error}",
  "tabs.attention.ringRemove": "Asks to remove a device from your Ring",
} as const;

export type AccessStringKey = keyof typeof S;

export function fmt(key: AccessStringKey, params?: Record<string, string | number>): string {
  const s: string = S[key];
  if (!params) return s;
  return s.replace(/\{(\w+)\}/g, (m, name: string) => (name in params ? String(params[name]) : m));
}
