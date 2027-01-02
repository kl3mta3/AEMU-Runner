# AEMU Runner

An optional, always-on copy of AEMU's engine with no window. Host it yourself, pair it with the AEMU desktop app, and Scheduled Tasks can run while your PC is off.

AEMU works without a runner. Nothing in the desktop app needs one.

## Suggested PC or VPS

The runner itself is small. Building it is the heavy part, and Coolify builds it on the server each time you deploy.

| | Smallest that makes sense | Suggested |
|---|---|---|
| CPU | 1 core | 2 cores |
| Memory | 1 GB | 2 GB |
| Free disk | 5 GB | 20 GB |
| System | 64-bit Linux with Docker | 64-bit Linux with Docker |

What those numbers are based on:

- **Sitting idle:** measured at about 14 MB of memory and almost no CPU.
- **Docker image:** about 330 MB.
- **Building:** compiling takes about 600 MB of disk on top of the image, and about a minute on a fast desktop PC. Expect several minutes on a small VPS. The memory a build needs has not been measured; 2 GB is the suggestion because builds of this kind can fail on 1 GB servers. On a 1 GB server, add swap.
- **Running tasks:** a session event only talks to GitHub, so it costs next to nothing. Repository events keep a copy of each repository in `/data`, so allow disk for the repositories you use. Script events use whatever your scripts use.

The server needs to reach `github.com` and `api.github.com`, and your PC needs to reach the server over HTTPS. A PC at home works too, if it stays on and you put it behind HTTPS.

## Install on Coolify

1. In Coolify, add a new resource from this repository.
2. Choose the **Dockerfile** build pack. The Dockerfile is at the top of the repository.
3. Set **Ports Exposes** to `4790`.
4. Give it a domain that starts with `https://`. AEMU refuses to pair with a runner on the internet over plain `http://`.
5. Under **Persistent Storage**, add a volume mounted at `/data`. Without it the runner forgets its pairing and sign-in on every deploy.
6. In AEMU on your PC, open **Settings**, **Runners**, click **+**, and click **Generate**. AEMU shows a secret, which stays with AEMU, and a line that starts with `AEMU_SECRET_HASH=`.
7. In Coolify, under **Environment Variables**, add `AEMU_SECRET_HASH` with the value from that line. Optionally set `AEMU_NAME` to the name you want to see in AEMU.
8. Deploy, then go back to AEMU and click **Pair**.

You never need to read the runner's log.

## Install with plain Docker

```
docker compose up -d --build
docker compose logs
```

First put the `AEMU_SECRET_HASH=` line from AEMU in a file named `.env` next to `docker-compose.yml`.

This listens on port 4790 of the machine. Put it behind HTTPS before pairing over the internet.

## Pair it with AEMU

1. In AEMU click **Settings**, then **Runners**, then **+**.
2. Enter a name and the runner's address, such as `https://runner.example.com` or `http://192.168.1.20:4790`.
3. Leave **Pair with** on **The runner's secret**. Click **Generate** for a new runner, or paste the secret you already made, and click **Pair**.
4. Click **Sign the runner in to GitHub**. AEMU shows a code; enter it on GitHub. The runner gets its own sign-in. Your computer's sign-in is never copied to it. The sign-in is kept through restarts, redeploys and times when GitHub cannot be reached; the runner keeps trying and carries on by itself. It only ends if GitHub cancels it, and the runner's card and Monitor then say when and why. GitHub keeps at most ten AEMU sign-ins for each person and cancels the one used longest ago when there are more. Signing out of AEMU on a computer frees that computer's; signing out a runner or the phone app does not, but you can clear old ones on GitHub under Settings, Applications, Authorized OAuth Apps, which signs AEMU out everywhere. To keep an always-on runner signed in without you, put a GitHub token in its `AEMU_GITHUB_TOKEN` setting: if its sign-in ever ends, it signs itself in again.

## Who can get in

- **Nobody without the secret or a device key.** Everything except a small health page is refused to a device that is not paired.
- **The runner only holds the hash of the secret.** Someone who reads the runner's settings cannot turn the hash back into the secret.
- **Pairing tries are limited per address.** Each internet address gets 5 pairing tries a minute. After 10 wrong secrets, keys or codes, pairing is blocked for that address for 15 minutes. If the same address does it again within 24 hours, it is blocked for 6 hours.
- **A block only affects the address that earned it.** Other addresses can still pair, and devices that are already paired keep working, even from a blocked address.
- **You can lift a block.** The Monitor lists blocked addresses with an **Unblock** button. Restarting the runner also clears them.
- **A computer paired with the secret is in charge.** It can add devices, remove devices and change the secret.
- **Other devices get a key.** In AEMU click **Add a device** on the runner. It shows a key that works once and for 15 minutes. On the other device choose **A device key** when adding the runner. A device added this way can use the runner but cannot add or remove devices or change the secret.
- **Revoking.** **Revoke everywhere** under **Devices you added** removes a device from every runner. If a runner cannot be reached, AEMU keeps the revoke and sends it when the runner is back.
- **Everyone paired shares the runner.** There is one GitHub sign-in and one set of tasks per runner.
- **Webhook calls need a key.** The address `/hook` on the runner lets other systems start, stop and check the runner's tasks. Every call needs a key made in AEMU under **Settings**, **Webhooks** and ticked for this runner, or GitHub's signature made with a key for GitHub. The runner keeps only a scrambled form of ordinary keys. After 10 wrong keys from one address, that address is refused for 15 minutes. With no keys, every call is refused.

## Keep it signed in

A runner signed in with the code keeps that sign-in through restarts and redeploys, but GitHub can still cancel it. To keep an always-on runner signed in without you, give it a GitHub token of its own. The token belongs to your GitHub account and has nothing to do with AEMU's own sign-in.

1. On GitHub open **Settings**, **Developer settings**, **Personal access tokens**, **Tokens (classic)** and click **Generate new token (classic)**.
2. Tick the scopes `repo`, `workflow`, `read:org` and `user`. Choose when it expires; **No expiration** never needs replacing.
3. If the runner is signed in now, click **Sign out of GitHub** on its card in AEMU. The runner only uses the token when it is not signed in.
4. Put the token in the runner's settings as `AEMU_GITHUB_TOKEN`: a line in its `.env` file, or an Environment Variable on Coolify.
5. Restart or redeploy the runner.

What the runner does with it:

- **Whenever it is not signed in, it signs in with the token.** That is when it starts, and by itself if its sign-in ever ends while it is running.
- **If GitHub refuses the token,** it has expired or been deleted. The runner's card and Monitor say it needs a new one, and a fault notification is sent. Until you replace it you can click **Sign the runner in to GitHub** and use a code. The runner also tries the token again every 5 minutes.
- **If you sign the runner out from AEMU,** it stays signed out until it restarts or you sign it in again.
- **The Monitor shows** "backup token set" while a token is in the settings, or "backup token refused, it needs a new one".

The runner's log says `Signed in to GitHub with the token from AEMU_GITHUB_TOKEN` when it uses it.

`AEMU_OAUTH_SECRET` is a second, optional setting, for a runner signed in with the code. It holds the client secret of the GitHub app your copy of AEMU signs in with. With it the runner asks GitHub whether a sign-in was really cancelled before giving it up, and cancels its old sign-in on GitHub when it is signed out or signed in again; the Monitor then shows "sign-in checks on". It does nothing for a runner that signs in with a token. See Settings below.

## Monitor

Click **Monitor** on a runner in AEMU. It opens a window that shows what is running now, the runner's Scheduled Tasks, recent runs and paired devices. Recent runs are in a list of their own that scrolls and holds the last 200; two lists above it show only running or finished runs, or only those that succeeded, failed, were missed or were stopped. The line at the top also says whether a backup token is set or was refused, and whether sign-in checks are on. From it you can stop what is running, turn tasks on and off, run or remove them, revoke devices, clear the cache, refresh the secret, and turn the relay, the video relay, the ntfy server, webhooks and direct-connection checks on or off. Each switch is remembered by the runner and takes effect at once, with no restart. Making and editing tasks stays in the Schedule tab.

- **Clear the cache** deletes the runner's own copies of your repositories. Nothing on GitHub is touched. It is refused while something is running.
- **Refresh the secret** gives the runner a new secret straight away, with no restart. Paired devices stay paired. The runner remembers the new one itself; if you later change `AEMU_SECRET_HASH` in its settings, that value takes over.

## Relay for phones

Every runner is also a relay for AEMU's remote control. When a phone cannot reach a PC directly, both connect out to the runner and it passes their data between them. The data is encrypted between the phone and the PC, so the runner cannot read it.

- **On by default.** Switch it off or on in the Monitor, under Upkeep. Switching it off cuts open links at once.
- **Only for your own devices.** A PC must be paired with this runner to wait for a phone here. A phone is only let in to meet a PC that is already waiting, under a random 64-character name the two share. Anything else is refused before any data is passed.
- **Limited.** 16 waiting PCs for each paired device, 4 phones for each PC, a speed cap for each link, a size cap for each message, links closed after 150 seconds of silence, and 60 connection tries a minute for each address. Addresses blocked for wrong pairing tries are blocked here too.
- **To use it:** in AEMU on the PC, open Settings, Remote control, choose **Private relay** and pick this runner.

**Direct-connection checks.** The runner also answers the small "what is my address" checks (STUN) that let a phone and a PC connect directly. They use UDP port 3478, which is separate from the web port:

- On Coolify, add `3478:3478/udp` under **Ports Mappings**. With plain Docker it is already in `docker-compose.yml`.
- If the runner's domain goes through a proxy such as Cloudflare, UDP does not pass through it. Set `AEMU_STUN_HOST` to a name or address that points straight at the server.
- If you skip this, nothing breaks. Phones fall back to other checks, and then to the relay.

## Video relay for live screens

A live screen normally connects the viewer straight to GitHub's machine. On some networks, mobile data above all, that fails. The runner can carry the video instead. It is off until you set it up and switch it on, because video uses this server's data.

**Set it up**

1. Pick a name or address that points straight at this server. It must not go through a proxy such as Cloudflare, because video uses UDP and proxies do not pass it.
2. Open these UDP ports to the server: `3479`, and `49160` to `49200`. On Coolify add `3479:3479/udp` and `49160-49200:49160-49200/udp` under **Ports Mappings**. With plain Docker they are already in `docker-compose.yml`.
3. In AEMU open **Settings**, **Runners**, **Monitor**. Under **Upkeep**, type that address in the box beside the video relay and click **Turn the video relay on**. The runner remembers the address. Setting `AEMU_TURN_HOST` on the runner fills the address in for you, but is no longer needed.

**How it behaves**

- **Only your paired devices can use it.** A device asks the runner for a pass that lasts 45 minutes. Without a valid pass the relay refuses.
- **It is only used when needed.** AEMU still tries a direct connection first and uses the relay when that fails.
- **One port per stream.** The port range sets how many live screens can pass through at once: 41 with the default range.
- **Turning it off** refuses new streams at once and makes every pass already handed out worthless. Streams already passing through end within about 10 minutes.
- **There is no speed cap on video**, so the limit on how much data it can use is the number of ports. Narrow `AEMU_TURN_PORTS` if you want fewer streams at once.

## Notifications through ntfy

The runner can stand in for an ntfy server, so the free ntfy phone app gets your AEMU notifications from your own runner.

1. In AEMU open **Settings**, **Notifications**, add **ntfy**, and choose this runner as the server. Type a topic that is long and hard to guess, then save.
2. In the ntfy app add a subscription to the same topic, tick **Use another server**, and enter the runner's address.

- **Only AEMU can send.** Messages come from an AEMU paired with the runner. Nobody else can post to a topic.
- **Only saved topics exist.** A topic works once AEMU has saved it to the runner; any other topic is refused. Anyone who knows a saved topic can read its messages, which is how ntfy works, so keep topics hard to guess.
- **Messages are kept for 12 hours**, in memory, so a phone that was offline catches up. They are gone if the runner restarts.
- **iPhones need a wake-up call.** Apple does not let the ntfy app stay connected in the background. For each message the runner sends ntfy.sh a scrambled form of the topic's address and the message's number, never the message itself, and ntfy.sh wakes the phone, which then fetches the message from the runner. This needs `AEMU_PUBLIC_URL` to be exactly the address typed into the ntfy app. Set `AEMU_NTFY_UPSTREAM=off` to turn it off; Android phones do not need it.

## Repositories on the runner

A paired device can ask the runner to clone a repository (`repoClone`), list the ones it holds (`repoList`), and work with them: status, branches, commit, pull, push, merge and the rest. The runner uses its own GitHub sign-in for this.

## Without a secret

If `AEMU_SECRET_HASH` is not set, the runner prints a pairing code in its log when it starts, such as `ABCD-1234`. It works once and for 30 minutes. In AEMU choose **The pairing code from the runner's log**. You can give such a runner a secret later from its Monitor.

## Two runners on one server

Two runners cannot share the same ports. Give the second one its own by setting these four where its other settings are, each to a value the first runner does not use:

```
AEMU_HOST_PORT=4791
AEMU_STUN_PORT=3480
AEMU_TURN_PORT=3481
AEMU_TURN_PORTS=49201-49240
```

Open the same UDP ports to the server if you use direct-connection checks or the video relay on that runner. If a deployment stops with "port is already allocated", this is the cause. The runner prints the ports it uses in its log when it starts, on the line that begins with "Ports:", and AEMU shows the same line on the runner's Monitor. Docker claims the ports before the runner starts, so the runner cannot pick free ones by itself.

## Settings (environment variables)

| Name | What it does |
|---|---|
| `AEMU_NAME` | The name shown in AEMU |
| `AEMU_PORT` | Port to listen on (default 4790) |
| `AEMU_HOST_PORT` | With `docker-compose.yml`: the port on the server that leads to the runner (default 4790) |
| `AEMU_HOME` | Where it keeps its data (default `/data`; keep this on a volume) |
| `AEMU_SECRET_HASH` | The hash of the runner's secret. AEMU makes the line for you with **Generate** |
| `AEMU_PAIR_CODE` | Only used when no secret is set: your own pairing code, at least 8 letters or numbers |
| `AEMU_GITHUB_TOKEN` | Optional. A GitHub personal access token that keeps the runner signed in without you. The runner uses it whenever it is not signed in: when it starts, and by itself if GitHub ends its sign-in, trying again every 5 minutes until GitHub accepts it. If GitHub refuses the token because it expired or was deleted, the runner's card and Monitor in AEMU say it needs a new one, a fault notification is sent, and you can sign the runner in with a code until you replace it. A classic token needs the scopes `repo`, `workflow`, `read:org` and `user`. Signing the runner out from AEMU holds until the runner restarts or is signed in again |
| `AEMU_OAUTH_SECRET` | Optional. The client secret of AEMU's GitHub app, 40 letters and numbers. With it the runner asks GitHub whether a sign-in was really cancelled before giving it up, and cancels the old sign-in on GitHub when it is signed out or signed in again. Without it the runner gives up a sign-in only after GitHub has refused it for 15 minutes |
| `AEMU_VAULT_KEY` | 64 hex characters used to encrypt the runner's stored secrets; without it the runner makes its own key file in its data folder |
| `AEMU_PAIR_LIMITS` | Set to `off` to turn the pairing rate limit and address blocking off completely. For testing only; the runner prints a warning when it starts |
| `AEMU_PAIR_TRIES_PER_MINUTE` | Pairing tries each address gets a minute (default 5). Raise it while testing |
| `AEMU_PAIR_WRONG_TRIES` | Wrong tries before an address is blocked (default 10). Raise it while testing |
| `AEMU_STUN_PORT` | UDP port for direct-connection checks (default 3478; 0 turns them off) |
| `AEMU_STUN_HOST` | Name or address phones are told to use for those checks. Needed when the domain goes through a proxy such as Cloudflare |
| `AEMU_TURN_HOST` | Optional. Fills in the video relay's address: a name or address that points straight at this server, not through a proxy. An address typed in the Monitor replaces it |
| `AEMU_TURN_PORT` | UDP port the video relay listens on (default 3479) |
| `AEMU_TURN_PORTS` | UDP port range it hands out for video, as `low-high` (default `49160-49200`) |
| `AEMU_RELAY_KB_PER_SECOND` | Speed cap for each relayed link, each way (default 2048) |
| `AEMU_PROXIES` | How many proxies sit in front of the runner, so limits count the real visitor. Leave it unset: the runner measures it on start by calling its own public address, and the log says what it found. Set it only to fix the number by hand |
| `AEMU_PUBLIC_URL` | The runner's public address, used for that measuring. On Coolify it is found automatically |
| `AEMU_NTFY_UPSTREAM` | Where the runner sends the wake-up call for iPhones using ntfy (default `https://ntfy.sh`). Set to `off` to send none |
| `AEMU_EXTRA_CA` | Path to an extra certificate to trust, for networks that inspect HTTPS |

## Where the code comes from

`src/main.rs` is the runner itself. The `engine` and `workflows` folders are copies of the same files in the AEMU desktop app, so the runner and the app always behave the same. Do not edit them here. Change them in the AEMU app's folder, then run this there to copy them across:

```
npm run sync-runner
```

Building the desktop app runs that copy too.

The copy leaves out the desktop app's GitHub client secret. The runner signs in with a code and never uses it.
