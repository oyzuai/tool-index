---
title: Keep release lines in the tool index while projects still use them
status: draft
implementation: none
updated: 2026-12-27
---

# Keep release lines in the tool index while projects still use them

## The proposal

The index lists a fixed number of release lines per tool, such as the newest
three for .NET. When a new line comes out, the oldest one goes, whether or not
people still use it.

We propose to name the **oldest line kept** instead. A new release then never
removes an old one. The oldest line moves up only by a reviewed change, and no
earlier than **two years after its publisher stops supporting it**.

![Today and proposed](diagrams/keeping-lines.svg)

## What is missing today

Checked on 27 December 2026 against the live index.

| Tool | Listed | Missing | Support for the missing line |
| --- | --- | --- | --- |
| Helm | 4.0 to 4.3 | all of Helm 3 | **still supported**, until 10 February 2027 |
| .NET | 9.0 to 11.0 | 8.0 | ended 10 November 2026 |
| kubectl | 1.35 to 1.38 | 1.34 and older | 1.34 ended 27 October 2026 |
| Node.js | 21 to 26 | 20, 18 | ended 30 April 2026 and 30 April 2025 |
| Go | 1.24 to 1.27 | 1.23, 1.22 | ended 12 August and 11 February 2025 |
| npm, pnpm | npm 10 to 12, pnpm 9 to 11 | npm 9, pnpm 8 | go with Node.js 18 |
| Gradle, Zig | Gradle 7 to 9, Zig 0.15 to 0.17 | Gradle 6, Zig 0.14 | no fixed dates |

Most of these were never listed: the count left them out from the start.
kubectl 1.34 is one we saw go, in the index update of 26 December, when 1.38
came in.

Rust has no lines. It keeps the newest 20 releases, so 1.89 and older are out.
Java has no such limit. Java 8 and 11 were missing because only the first page
of the publisher's list was read, which is fixed and due in the next update.
Python follows what its publisher's current release holds, a separate problem
that tool-index 185 covers.

**The next likely loss:** npm 13 would remove npm 10, the version that comes
with Node.js 22, which is supported until 30 April 2027.

## What people notice

We asked released oyzu 0.4.0 and a current development build for each tool.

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
   an SDK only from a record. Other tools keep their newest three per line.

| Tool | Oldest line to start with |
| --- | --- |
| .NET | 8.0 |
| Node.js, npm, pnpm | 18, 9, 8 |
| Java | 8 |
| Go | 1.22 |
| Helm | 3.16 |
| Gradle | 7, as today |
| Zig | 0.14 |
| kubectl, Rust | 1.29 and 1.83, to be checked against their publishers |

An old line isn't a safe line, so oyzu should say when support has ended or a
version misses security fixes. The dates need a signed file of their own beside
the index: released oyzu refuses an index with a field it doesn't know.

## What it takes

- tool-index 199 adds the `oldest` setting and uses it for .NET.
- tool-index 184 does the same for Java, Node.js, npm and pnpm.
- Left: Go, Helm, kubectl, Zig and Rust, then removing the old setting.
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

Two years, chosen by the project's coordinator on 27 December 2026; Micah can
change it. One year would drop Node.js 18 now and .NET 8 in November 2027.
Three years would add .NET 6 and 7.

## Sources

[.NET](https://builds.dotnet.microsoft.com/dotnet/release-metadata/releases-index.json),
[Node.js](https://github.com/nodejs/Release/blob/main/schedule.json),
[Helm](https://helm.sh/blog/helm-v3-end-of-life),
[Kubernetes](https://www.kubernetes.io/releases/patch-releases/),
[Go](https://endoflife.date/go)
