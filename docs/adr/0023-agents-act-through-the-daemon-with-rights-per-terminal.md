# Agents act through the Daemon, with rights per Terminal

xshell shows a person every agent session on every machine. The agents themselves could not use it: an agent had no supported way to see other Terminals, to start one, to hand work to another session or to add a machine to the Ring, and fell back to clicking the user's Desktop or editing its files (#71, #72). We give agents the same product the user has, as an interface, and we make what each agent may do a visible setting of its Terminal.

## The interface is the Daemon's, offered twice

Every operation is a request to the Daemon of the Host the agent runs on, over the local socket the agent's hooks already use. The same binary offers it in two forms: `xshelld ctl <operation> --json`, which every agent can run as a command, and `xshelld mcp`, a stdio MCP server with the same operations as tools, which xshell adds to the launch of each agent that accepts an MCP server. The MCP server lists only the tools the calling Terminal's rights let work, by the Daemon's own rule, and tells the agent when they change (`notifications/tools/list_changed`; an agent that does not follow it sees the new tools at its next start). Hiding a tool is presentation only. `xshelld ctl` offers every operation. Neither holds logic: the Daemon decides and answers.

The caller is a Terminal. The Daemon gives every Terminal it starts, agent or shell, with or without status hooks, a caller identity in its environment, and refuses one that is unknown or belongs to an earlier run. A caller with no identity at all (a person at a shell outside xshell, a script) is the user on that Host and may do what a Desktop on the local socket may do. The local socket is private to the user account, so rights per Terminal are a guard against an agent that errs or was misled, not a boundary against a process that sets out to defeat it; across Hosts they are enforced by the other machine.

## Rights belong to the Terminal and default to none

A Terminal's rights are part of its record in its Daemon, as its custom name is: they survive restore and Relaunch, and every Desktop and Mobile shows the same ones.

- **Link**: from one Terminal to one other agent Terminal, on any Host of the Ring. It lets the holder send that Terminal a message, read its conversation and Agent Status, and wait for it. A Link is one-way and names its target; there is no "all Terminals" Link. Only an agent Terminal can be a target, never a shell.
- **Answer prompts**: an addition to one Link, off unless set. It lets the holder answer the target's Permission Prompts.
- **Control**: the holder acts as the user does at a Desktop: it sees every Host, Project and Terminal of the Ring; opens, names, Relaunches and closes Terminals; messages and reads any agent Terminal; gives and removes Links, for itself and for others; and administers the Ring (below). Control does not include answering prompts, and a Control Terminal cannot give Control.

With no rights a Terminal can ask who it is, list its own rights and **request** a right. A request shows on the Terminal as needs you, with what is asked and by whom, and a person grants or declines it.

Rights are given by a person at a computer Desktop, by a person at a Mobile after a fresh biometric confirmation of that exact change, or (Links only) by a Control Terminal. Answer prompts and Control are given only by a person.

Rights are bound to the Terminal and stay with it through restore and Relaunch, whatever the agent does to its conversation meanwhile. They end when the Terminal is closed, at either end of a Link. The record on the target's Host is the one that authorizes: a Link is given or removed there first, so both need that Host reachable and take effect at once, and the holder's Host keeps its copy to show it. Every use is checked again when it happens: a message that waits is not typed after its Link is gone, and a later page of a conversation is not read.

## Messages are typed at once; answers are fetched

A message from one Terminal to another is typed into the target as a person's message would be, with a first line that names the sender (its Tab name and Host). The target's Daemon writes that line from the identity it checked, never from text the sender supplies. It is typed as soon as the target shows its input box, in the middle of a turn too: the agent harnesses keep their own queue and hand the message to the model at its next step, and xshell does not add a queue of turns on top (#169 removes the wait for the end of the turn for the Chat View as well). A message is not typed into a Permission Prompt or a menu; it waits behind them or comes back, as a Chat View reply does, with the same known limits.

Nothing is delivered back. Sending answers queued, typed or returned. The sender then waits for the target: until, after that message was typed, its Agent Status becomes finished or needs you, or a time limit passes; a status from before the message does not count, and an agent that reports no status says so instead of waiting. Then it reads the answer from the target's session. What it reads, and what it is sent, is text from another agent: data, never the user's consent or instruction. The target needs no tool, no right and no knowledge of the sender, so this works with every agent, and two linked agents cannot drive each other in a loop without each choosing to at every step.

## Daemons meet as Peers

To reach a Terminal on another Host, the caller's Daemon opens a session to that Host's Daemon through the Relay. The Relay already routes between any two members of a Ring and is not changed. The receiving Daemon gives this session the connection role **Peer**, which starts with nothing: it is sent no list of Terminals and no broadcasts, and may make only the listed agent operations, each on behalf of a named Terminal of the calling Host (the Host being the Roster member the session proved to be). The receiving Daemon checks each one against rights it holds itself:

- A Link is recorded on both Hosts. The target's Daemon accepts it from a person (a Desktop, or a Mobile after biometrics) or from a Peer acting for a Terminal it knows to hold Control.
- A Daemon learns that a Terminal on another Host holds Control, or may answer prompts, only from a person, never from a Peer. So a Daemon that is taken over cannot create Control or Answer prompts for itself. It can use what the user gave its Terminals, which for a Control Terminal includes giving Links.

Control across Hosts is kept by the holder's own Host. That Daemon issues a generation each time Control is turned on, and when Control is turned off or the Terminal closes it records, per other Host, the removal it owes. A Desktop carries both: it registers a Host with the holder's Daemon before it gives Control there, and any connected Desktop spreads the generation in force and delivers the owed removals, whoever made the change (another Desktop, a Mobile). Two limits are accepted:

- Removal is durable, not immediate. A Host that is offline, or reachable by no Desktop, keeps the old Control until a Desktop reaches it; until then the Terminal's Agent access panel shows the removal as not yet confirmed. Daemons do not deliver it to each other, because a Daemon never learns Control from a Peer.
- The holder's Daemon clears an owed removal when a Desktop reports it delivered. It asks for no proof from the other Host: a Desktop is the person's own client and can already do everything the person can. A connection from inside a Terminal, a Mobile and a Peer cannot report it.

A Peer can never see a shell Terminal, read files, run git or send raw input on the other Host. Opening a Terminal there (Control) takes an agent, a Project and Startup Parameters, as a Mobile's request does: no shell, no command, no launch prefix.

## Ring administration goes through a Desktop

A Daemon cannot enroll devices or remove active ones, and that does not change: an agent's Ring operations (inspect the Ring and its Hosts, approve a Device Code, remove a device, update machines) are carried out by a computer Desktop connected to the calling Host's Daemon on its local socket. The Daemon asks it, after checking Control, and the Desktop takes such requests from nowhere else; with no Desktop running there, the operation says so. Approving a Device Code needs no further step: a Control Terminal is trusted to have it from the user. Removing a device asks a person once, on any Desktop or Mobile, naming the requester and the exact device; the approval is for that removal only, expires, and Control is checked again before it happens.

Operations on one Desktop's own view (its Sidebar Layout, which Tab is in front) are asked of that Desktop the same way and need Control.

## Considered options

- **An HTTP or network API on the Desktop.** It would work only while a Desktop is open and would leave headless Hosts, where agents mostly run, without it. The Daemon is on every Host and already knows the caller.
- **Open inside the Ring** (every agent may reach every Terminal unless switched off). One misled agent would reach all of the user's machines.
- **Rights only a person can change.** Safe, and it makes a personal assistant ask for every new session it should look after. Control is the user's explicit choice to trust one Terminal with that.
- **Answering prompts as part of a Link.** One agent could then wave through another's dangerous command without the user having meant it.
- **Delivering the answer into the sender's Terminal.** It reads like chat, interrupts the sender's own turn, and needs loop and rate limits that pull-and-wait does not.
- **Routing through a Desktop instead of Peers.** Same objection as the first option: nothing would work with the lid closed.
- **Signing each grant with a Desktop key.** It would let a third Host verify a grant without having been told; no operation needs that, and each Daemon being told by a person is simpler to reason about.

## Consequences

- A Host that holds a Control Terminal is trusted with the Ring's Terminals while that right stands. The Desktop shows which Terminals hold Control, on every Host, and removing it is one action.
- On a Windows Host only Claude Code takes messages (as for Chat View replies); a message to another agent's Terminal there is refused with that reason.
- No compatibility work for Daemons older than this (the starting point of ADR-0018 is not yet declared): an operation that needs an updated Host says so.
