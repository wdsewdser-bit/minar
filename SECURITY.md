[简体中文](SECURITY.zh-CN.md)

# Security

## Supported versions

Security problems are fixed in the newest release. Please [update](docs/getting-started.md#update) first and see whether the problem is still there.

## Report a problem

Do not describe a security problem in a public issue. On GitHub open the tab *Security* of this repository and choose *Report a vulnerability*: only the
maintainers can read this report. If you do not see the button, open an issue that only says that you have found a security problem, without any details,
and wait for an answer.

Write which version you use (`harness --version`), on which system, what an attacker can do, and how to repeat it. Remove keys, tokens and private text
first.

## What Minar assumes

Minar is made for one person. It trusts you, your user account, the devices you have paired, your projects, and the tools and providers you have added. It
is not a service for several people who do not trust each other.

## What Minar protects

- **Access.** The server listens only on your own computer (`127.0.0.1`) until you allow your network. Then it also listens on private addresses such as
  192.168.x.x, never on a public one.
- **Devices.** Whoever comes in through the network needs the token of a paired device. A pairing code works once and only for two minutes. The key for
  this computer is not accepted through the network. You can remove a device at any time.
- **Rights.** A device that was paired with a code can read, write, approve and restore files. It cannot change settings, sign-ins or devices, and it
  cannot delete sessions.
- **Other websites.** The server checks the address and the origin of each request, so that a page of someone else in your browser cannot use Minar.
- **Actions.** By default Minar asks before it changes a file or runs a command. [Approvals](docs/features.md#approvals) describes the rules.
- **Built-in browser.** It opens only sites you have allowed and refuses addresses in your private network. [Tools](docs/tools.md#browser) has the details.
- **Keys.** Saved keys are in the credential manager on Windows, and in files that only your user can read on Linux and macOS. The settings page never
  shows them again.

## What Minar does not protect

- **Minar is not a sandbox.** Commands run with the rights of your user. A hostile model, tool, package or project that can run a command can do everything
  you can do. Approvals and checks of paths prevent mistakes. They do not stop an attacker.
- **Other users of the same computer.** Whoever opens `http://127.0.0.1:8787` on this computer is signed in with all rights, also from another user
  account. Do not run Minar on a computer that you share with people you do not trust.
- **Text can give orders.** A website, a file or the output of a tool can contain instructions for the model. Read what an approval card shows before you
  allow it.

## Run it safely

- Never forward a port from the internet to Minar. To reach it from outside, use a VPN. If you must use a tunnel, let it end at the network address that
  asks for a pairing code, never at `127.0.0.1`: there every request counts as yours.
- Use `全部允许` (allow everything) only with projects and models you trust.
- Run Minar in a virtual machine or under a user account of its own if you work with code, tools or MCP servers you do not trust. Give it only the files,
  keys and network access it needs there.
- Keep [backups](docs/operations/backup.md) as safe as the originals: they contain your conversations and your sign-ins.
