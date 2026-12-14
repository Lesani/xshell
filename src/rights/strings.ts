// Every user-facing string of "Agent access" (Lesani/xshell#176, ADR-0023). Wording is the
// copy owner's table (/scratch/sprint14/copy-slice4.md), verbatim; keys marked "not in the copy
// table" were added by the implementer and are listed for copy review. The app has one locale.

export const S = {
  "access.menu.unavailable.inProcess": "This Terminal runs in Desktop and doesn’t support Agent access.",
  "access.menu.unavailable.shell": "Agent access is only available for Terminals running an agent.",
  "access.menu.unavailable.offline": "Reconnect this Terminal’s Host to manage Agent access.",
  "access.menu.unavailable.unsupported": "Update xshell on this Host to use Agent access.",
  "access.menu.unavailable.gone": "This Terminal is no longer available.",
  "access.panel.title": "Agent access for {tab}", // was access.dialog.title: the side panel's heading
  "access.panel.button": "Agent access", // not in the copy table: the side panel's rail button
  "access.control.label": "Control",
  "access.control.desc": "Let this agent act as you in xshell on every Host. Control does not let it answer Permission Prompts.",
  "access.control.confirm.title": "Turn on Control?",
  "access.control.confirm.body": "This agent can see, open, name, relaunch and close Terminals on every Host. It can message any agent, read its conversation, give and remove Links, approve devices joining your Ring, and request device removal. Control does not let it answer Permission Prompts. Control stays on until you turn it off or close this Terminal.",
  "access.control.confirm.ok": "Turn on Control",
  "access.links.heading": "Links from {terminal}",
  "access.links.desc": "A Link lets this agent message the other agent, read its conversation and wait for its reply.",
  "access.links.empty": "This agent has no Links to other Terminals.",
  "access.links.add": "Add Link…",
  "access.link.answer.label": "May answer Permission Prompts",
  "access.link.answer.confirm.title": "Allow answers to Permission Prompts?",
  "access.link.answer.confirm.body": "{holder} can approve actions in {target}, including running commands, without showing you the Permission Prompt.", // slice 5 final strings
  "access.link.answer.confirm.ok": "Allow answers",
  "access.link.remove": "Remove Link",
  "access.link.by.desktop": "Given on Desktop",
  "access.link.by.mobile": "Given on Mobile",
  "access.link.by.user": "Given on the command line",
  "access.link.by.terminal": "Given by {name}",
  "access.inbound.heading": "Links to {terminal}",
  "access.inbound.desc": "These agents may message this agent and read its conversation. Agents with Control can too.",
  "access.inbound.empty": "No other Terminals have a Link to this one.",
  "access.inbound.unknownHost": "xshell doesn’t recognize the Host that holds this Link.",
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
  "access.grant.confirm.body.link": "{holder} can message {target}, read its conversation and wait for its reply. Answering Permission Prompts is not included.",
  "access.grant.confirm.body.linkAnswer": "{holder} can message {target}, read its conversation and wait for its reply. {holder} can also approve actions in that Terminal, including running commands, without you seeing the Permission Prompt.",
  "access.grant.confirm.body.existing": "{holder} already has a Link to {target}. Giving access won’t change that Link.",
  "access.grant.confirm.body.existingAnswer": "{holder} already has a Link to {target}. Giving access lets {holder} answer Permission Prompts. It can approve actions in that Terminal, including running commands, without you seeing the Permission Prompt.",
  "access.grant.confirm.ok": "Give Link",
  "access.picker.title.add": "Choose a Terminal for this Link",
  "access.picker.title.grant": "Choose a Terminal for this request",
  "access.picker.search": "Search agent Terminals…",
  "access.picker.empty": "No matching agent Terminals.",
  "access.picker.cancel": "Cancel", // not in the copy table
  "access.picker.shell": "Shell", // not in the copy table: the Tab bar's word for a shell Terminal
  "access.picker.disabled.shell": "Only Terminals running an agent can receive a Link.",
  "access.picker.disabled.noRing": "Both Hosts must be in your Ring to add this Link.",
  "access.picker.disabled.holderUnsupported": "Update xshell on this agent’s Host to add Links to other Hosts.",
  "access.picker.disabled.linked": "This agent already has a Link to this Terminal.",
  "access.picker.existing": "Existing Link",
  "access.picker.disabled.offline": "This Host is offline.",
  "access.picker.disabled.unsupported": "Update xshell on this Host to add a Link.",
  "access.picker.unknownHost": "{id} · Unknown Host",
  "access.ref.otherHost": "{id} · {host}",
  "access.link.onHost": "On {host}",
  "access.link.halfLinked": "The agent still has this Link on {target}, but {holder} has no copy. You can remove the Link here.",
  "access.link.notConfirmed": "Couldn’t confirm this Link on {target}. Don’t assume it’s gone.",
  "access.link.removalPending": "The agent still has this Link on {host} until xshell can reach that Host and remove it.",
  "access.control.hostPending": "Turning on Control on {host} has not been confirmed.",
  "access.control.hostStale": "A newer Control change on {host} blocked this one. Review Agent access before trying again.",
  "access.control.removalPending": "The agent still has Control on {host} until xshell can reach that Host and remove it.",
  "access.note.holderLater": "The change took effect, but xshell couldn’t update its copy on {host}.",
  "access.note.removalPending": "The agent still has this Link on {host} until xshell can reach that Host and remove it.",
  "access.note.requestOpen": "The Link was given, but xshell couldn’t mark the request as answered.",
  "access.mark.control": "Holds Control",
  "access.mark.links": "Links: {n}",
  "access.mark.asks": "Pending requests: {n}",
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
  "access.err.halfLinked": "The change may still be in effect on the target’s Host. Check the Link there before trying again.",
  "access.err.conflict": "Agent access changed. Review it before trying again.",
  "access.err.bothHosts": "Reconnect both Hosts to make this change.",
  "access.err.unknownHost": "xshell couldn’t find this Host in your Ring.",
  "access.err.saveFailed": "xshell couldn’t save the change. Check Agent access before trying again.", // slice 5 final strings
  "access.addAcross.confirm.title": "Add a Link to another Host?", // slice 5 final strings
  "access.addAcross.confirm.body": "{holder} on {holderHost} can send messages to {target} on {targetHost}, read its conversation, and wait for a reply.", // slice 5 final strings
  "access.addAcross.confirm.ok": "Add Link", // slice 5 final strings
  "access.debt.heading": "Removals not yet confirmed", // slice 5 final strings
  "access.debt.link": "Link to {target}", // slice 5 final strings
  "access.debt.control": "Control on {host}", // slice 5 final strings
  "access.control.remote": "The agent still has Control on {host}.", // slice 5 final strings
  "access.store.error": "xshell couldn’t save its list of pending changes. Some changes may not be retried: {error}", // slice 5 final strings
  "access.err.failed": "Couldn’t change Agent access: {error}",
  "access.updateNeeded": "Check for xshell updates on Desktop and the Terminal’s Host.",
  "access.pending": "Waiting for Host confirmation…",
  // Slice 6: an agent with Control asks to remove a device from the Ring. Final copy from
  // Sol's review (sol-s6.md, "Final strings"); the device's role uses the Settings → Ring words.
  "access.request.unknown": "Update xshell to review this request.",
  "access.ask.ringRemove.title": "“{tab}” asks to remove “{device}” from the Ring",
  "access.ask.ringRemove.device": "{name} · {role} · {key}",
  "access.ask.ringRemove.reason": "Reason: {reason}",
  "access.ask.ringRemove.expiresIn": "Expires in {time}",
  "access.ask.ringRemove.expired": "This request has expired.",
  "access.ask.ringRemove.confirm.title": "Remove “{device}” from the Ring?",
  "access.ask.ringRemove.warning": "This device will lose Ring access immediately. You can’t undo this here. To add it back, pair it again.",
  "access.ask.ringRemove.approve": "Remove",
  "access.ask.ringRemove.decline": "Decline",
  "access.ask.ringRemove.removing": "Removing…",
  "access.ask.ringRemove.approved": "Removal approved",
  "access.ask.ringRemove.removed": "Removed from the Ring", // not in Sol's table (implementer's draft)
  "access.ask.ringRemove.declined": "Declined",
  "access.ask.ringRemove.err.offline": "Couldn’t reach the Relay.",
  "access.ask.ringRemove.err.conflict": "The Ring changed during removal.",
  "access.ask.ringRemove.err.uncertain": "Couldn’t confirm removal. Check Settings → Ring.",
  "access.ask.ringRemove.err.busy": "Another Ring change is in progress.",
  "access.ask.ringRemove.err.noDesktop": "Open xshell on the agent’s Host.",
  "access.ask.ringRemove.err.noRight": "The agent no longer has Control.",
  "access.ask.ringRemove.err.staleRun": "The agent’s Terminal was relaunched or closed.",
  "access.ask.ringRemove.err.changed": "The device’s Ring membership changed.",
  "access.ask.ringRemove.err.expired": "The removal deadline passed.",
  "access.ask.ringRemove.err.failed": "Couldn’t remove the device: {error}",
  "tabs.attention.ringRemove": "Asks to remove a device from the Ring",
} as const;

export type AccessStringKey = keyof typeof S;

export function fmt(key: AccessStringKey, params?: Record<string, string | number>): string {
  const s: string = S[key];
  if (!params) return s;
  return s.replace(/\{(\w+)\}/g, (m, name: string) => (name in params ? String(params[name]) : m));
}
