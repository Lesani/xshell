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
  "access.inbound.unknownHost": "This Terminal’s Host is no longer in your Ring. Its Link ends there.", // slice 5, for copy review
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
  "access.picker.disabled.shell": "Links are only for Terminals running an agent.", // slice 5, for copy review
  "access.picker.disabled.noRing": "Links between Hosts need both Hosts in your Ring.", // slice 5, for copy review
  "access.picker.disabled.holderUnsupported": "Update xshell on this agent’s Host to add Links to other Hosts.", // slice 5, for copy review
  "access.picker.disabled.linked": "This agent already has a Link to this Terminal.",
  "access.picker.existing": "Already linked", // not in the copy table (review finding 1)
  "access.picker.disabled.offline": "This Host is offline.",
  "access.picker.disabled.unsupported": "Update xshell on this Host to add a Link.",
  "access.picker.unknownHost": "{id} · Unknown Host",
  "access.ref.otherHost": "{id} · {host}", // slice 5, for copy review: a Terminal on another Host not in its list
  "access.link.onHost": "On {host}", // slice 5, for copy review
  "access.link.halfLinked": "Half-linked: {target} still allows this Link, but {holder} has no record of it. Remove it to clean up.", // slice 5, for copy review
  "access.link.notConfirmed": "{target} has no record of this Link, so it doesn’t work. Remove it to clean up.", // slice 5, for copy review
  "access.link.removalPending": "Removal not yet confirmed on {host}. The Link still works there until {host} is back online.", // slice 5, for copy review
  "access.control.hostPending": "Not yet on {host}. It gets Control there when it’s back online.", // slice 5, for copy review
  "access.control.hostStale": "Not on {host}: Control was changed there from another device. Turn Control off and on again to retry.", // slice 5, for copy review
  "access.control.removalPending": "Removal not yet confirmed on {host}. This agent keeps Control there until {host} is back online.", // slice 5, for copy review
  "access.note.holderLater": "Done. {host} shows the change when it’s back online.", // slice 5, for copy review
  "access.note.removalPending": "The Link will be removed when {host} is back online. Until then it still works.", // slice 5, for copy review
  "access.note.requestOpen": "The Link is given, but the request couldn’t be marked as answered.", // slice 5, for copy review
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
  "access.err.notConfirmed": "Couldn’t confirm the change. Check Agent access before trying again.",
  "access.err.halfLinked": "Couldn’t finish the Link on both Hosts or undo it. Remove it to clean up.", // slice 5, for copy review
  "access.err.conflict": "Agent access changed on another device. Check it and try again.", // slice 5, for copy review
  "access.err.bothHosts": "Reconnect both Hosts to change this Link.", // slice 5, for copy review
  "access.err.unknownHost": "This Host is no longer in your Ring.", // slice 5, for copy review
  "access.err.failed": "Couldn’t change Agent access: {error}",
  "access.updateNeeded": "Check for xshell updates on Desktop and the Terminal’s Host.",
  "access.pending": "Waiting for Host confirmation…",
} as const;

export type AccessStringKey = keyof typeof S;

export function fmt(key: AccessStringKey, params?: Record<string, string | number>): string {
  const s: string = S[key];
  if (!params) return s;
  return s.replace(/\{(\w+)\}/g, (m, name: string) => (name in params ? String(params[name]) : m));
}
