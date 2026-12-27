---
title: Keep release lines in the tool index while projects still use them
status: draft
implementation: retention in tool-index #199, #202 and #201; client warnings pending
updated: 2026-12-27
---

# Keep release lines in the tool index while projects still use them

## The proposal

The index used to list a fixed number of release lines per tool, such as the
newest three for .NET. When a new line came out, the oldest one could drop out
even while projects still used it.

We propose to name the **oldest line kept** instead. A new release then never
removes an old one. The oldest line moves up only by a reviewed change, and no
earlier than **two years after its publisher stops supporting it**.

![Today and proposed](diagrams/keeping-lines.svg)

## What was missing before the change

This snapshot shows the index before #199 and #202 restored older lines.

| Tool | Listed | Missing | Support for the missing line |
| --- | --- | --- | --- |
| Helm | 4.0 to 4.3 | all of Helm 3 | **still supported**, until 10 February 2027 |
| .NET | 9.0 to 11.0 | 8.0 | ended 10 November 2026 |
| kubectl | 1.35 to 1.38 | 1.34 and older | 1.34 ended 27 October 2026 |
| Node.js | 21 to 26 | 20, 18 | ended 30 April 2026 and 30 April 2025 |
| Go | 1.24 to 1.27 | 1.23, 1.22 | ended 12 August and 11 February 2025 |
| npm, pnpm | npm 10 to 12, pnpm 9 to 11 | npm 9, pnpm 8 | go with Node.js 18 |
| Zig | 0.15 to 0.17 | 0.14 and 0.13 | 0.15 replaced 0.14 on 19 August 2025 and 0.14 replaced 0.13 on 5 March 2025 |

Most of these were never listed: the count left them out from the start.
kubectl 1.34 is one we saw go, in the index update of 26 December, when 1.38
came in.

Rust kept the newest 20 releases across all lines, leaving out 1.89 and older.
#202 now keeps Java from 11. Java 8 waits for a newer pinned oyzu that can
produce its records. Python still follows the publisher's current release.
#185 will look through earlier releases and extend coverage back to Python 3.8.

Under the old rule, npm 13 would have removed npm 10, which comes with
Node.js 22. Node.js 22 is supported until 30 April 2027.

## What people notice

Before these index changes, we asked released oyzu 0.4.0 and a development
build for each tool.

- **A line, such as `node@20`:** refused by both. The development build names
  the exact version to use instead.
  Helm is the exception: oyzu takes only an exact Helm version or `latest`.
- **An exact version, such as `node@20.19.5`:** works in both, straight from
  the publisher.
- **.NET:** the development build refuses exact versions too, so the next
  release would. 0.4.0 doesn't.
- **Companies with an approved tool list:** anything the index lacks is
  refused, exact versions included. This is from reading the code, not a run.

## The rule in detail

1. Every tool that counts by line names its `oldest` line. The setting that
   counts lines goes away, so nothing drops out unnoticed.
2. `oldest` moves up only in a reviewed change that states when support ended.
   Two years gives a project time to move, and keeps .NET 8 until at least
   10 November 2028.
3. Tools without support dates follow what they belong to: npm and pnpm follow
   Node.js. For the rest, support counts as ended when the publisher moves on
   to a newer line.
4. .NET keeps a record for every stable SDK in its lines, because oyzu installs
   an SDK only from a record. Java retains up to 50 records per line to support
   older patches. The other tools below keep up to three per line.

| Tool | Oldest line | Support for that line |
| --- | --- | --- |
| .NET | 8.0 | Ended 10 November 2026 |
| Node.js, npm, pnpm | 18, 9, 8 | Node.js 18 support ended 30 April 2025 |
| Java | 11 | Java 8 waits for a newer pinned oyzu |
| Go | 1.22 | Ended 11 February 2025 |
| Helm | 3.16 | 3.17 replaced it on 15 January 2025. Helm 3 security fixes continue until 10 February 2027 |
| kubectl | 1.29 | Ended 28 February 2025 |
| Rust | 1.83 | 1.84 replaced it on 9 January 2025 |
| Zig | 0.13 | 0.14 replaced it on 5 March 2025. Keep it through at least 5 March 2027 |
| Python | 3.9 | Ended 31 October 2025. #185 will extend the floor to 3.8 |
| Maven | 3.8 | End-of-life. The last release was 14 June 2025 |
| Ant | 1.9 | Ended 19 June 2024 |
| Gradle | 7 | Ended 31 July 2025 with Gradle 9.0 |

An old line isn't a safe line, so oyzu should say when support has ended or a
version misses security fixes. The dates need a signed file of their own beside
the index: released oyzu refuses an index with a field it doesn't know.

## Publishing support dates

The unsigned build collects publisher dates from `config/support.toml`,
Microsoft's .NET release feeds, and the Node.js schedule and release feed.
It also derives the security update to use for older .NET SDKs and Node.js
versions. The build proposes `index/support.json` through the existing index
review. A date that moves earlier or disappears needs a person's approval.
Published dates need a day from the publisher or an explicit publisher rule
tied to a dated release. The retention rule can still use replacement dates
when a publisher gives no support date.

The release job stamps the committed facts with the index's serial and
expiry, then signs and verifies the optional pair with the main release
identity. Client warnings are a separate change.

![How support facts reach a release](diagrams/support-dates.svg)

## What it takes

- #199 added the `oldest` setting and used it for .NET.
- #202 set the oldest lines for Java, Node.js, npm and pnpm.
- #201 sets the other floors and removes the line count.
- Size: .NET's 112 extra versions take the index from 37.5 to 39.6 MB. oyzu
  accepts up to 256 MB.

## Considered and not chosen

- **Dropping lines automatically by date.** It needs a trusted source of
  support dates for every tool, several have none, and a wrong date would
  remove versions again.
- **A larger count.** It only postpones the same surprise.
- **Never dropping anything.** Simple, but it keeps offering versions with
  known flaws forever.

## Decided

At least two years, decided by the maintainer on 27 December 2026. One year would drop Node.js 18 now and .NET 8 in November 2027.
Three years would add .NET 6 and 7.

## Sources

[.NET](https://builds.dotnet.microsoft.com/dotnet/release-metadata/releases-index.json),
[Node.js](https://github.com/nodejs/Release/blob/main/schedule.json),
[Helm](https://helm.sh/blog/helm-v3-end-of-life),
[Kubernetes](https://www.kubernetes.io/releases/patch-releases/),
[Go](https://go.dev/doc/devel/release#go1.24.0),
[Rust](https://blog.rust-lang.org/2025/01/09/Rust-1.84.0/),
[Zig](https://ziglang.org/download/index.json),
[Python](https://www.python.org/downloads/release/python-390/),
[Maven](https://maven.apache.org/docs/history.html),
[Ant](https://ant.apache.org/antnews.html),
[Gradle lifecycle](https://docs.gradle.org/current/userguide/feature_lifecycle.html#eol_support),
[Gradle releases](https://gradle.org/releases/#9.0.0)
