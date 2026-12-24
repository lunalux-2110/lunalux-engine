# Security

## Reporting a problem

Report a security problem privately, through GitHub:
on this repository, open **Security → Report a vulnerability**.

Please do not open a public issue for it.
Say what an attacker could do, on what network position, and how to reproduce it.
You will get an answer there.

## What LunaLux exposes

Each machine runs one LunaLux engine. It listens in two places.
The NMOS address is the media network's, unless you set NMOS to a separate control network.

| Where | Who can use it |
|---|---|
| `127.0.0.1:7810` | Anything running on the same machine. No token |
| This machine's NMOS address, port 7810 | Other machines, with the site token |

It also serves what NMOS requires, on the same address:
the IS-04 Node API and the IS-05 Connection API, with no authentication, as NMOS expects on a production network.
And it sends and receives ST 2110 multicast, which carries no authentication of its own.

Walls and Viewer listen on loopback only. Other machines reach them through the engine, with the token.
Run logs are never served on the network.

## What the site token protects

The site token is one word, set on every machine of a site.
Another machine must present it to open this machine's Settings or use its API.

It keeps out:

- a machine on the network that does not know the word;
- a stray browser tab or script on another machine.

It does **not**:

- encrypt anything. It travels in plain HTTP, and is stored in plain text in the settings file;
- identify a person. Everyone with the word can do everything;
- protect NMOS. IS-04 and IS-05 answer anyone on the network;
- protect the media. Anyone on the media network can send or join multicast.

Some actions are refused from the network even with the token:
anything that raises a dialog or asks for a password needs a person at the machine.

## How to run it

LunaLux assumes a closed production network, the same trust NMOS and ST 2110 assume.

- Keep the media network separate from the office network and the internet.
- Set a site token on every machine, and change it if it leaks. **New token** in Settings makes one.
- Do not put a LunaLux machine's media address on a network with hosts you do not trust.

TLS and per-user identity (NMOS IS-10) are not implemented yet.

## Supported versions

Fixes go into the next release. Before 1.0, only the latest release is supported.
