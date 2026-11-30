# Changelog

## Unreleased

### Bug Fixes

* **orchestrator:** the review adoption sweep skips an already-watched pull request rather than its
  whole ticket, and probes the ticket's own repository for `symphony/<key>*` heads, so a ticket's
  second pull request (e.g. `symphony/<key>-apple`) gets a watch row and a reviewer (STUDIO-1839).
* **orchestrator:** re-dispatch unread mid-run review summonses once, carrying queued bodies into the
  next run's first prompt across restart; require exact host notification provenance so an author's
  own reply cannot bypass the STUDIO-1045 run-window guard (STUDIO-1835).

## [0.3.9](https://github.com/makewhatis/rhapsody/compare/v0.3.8...v0.3.9) (2026-11-30)


### Features

* **agent:** isolate configured cluster credentials (STUDIO-2396) ([#420](https://github.com/makewhatis/rhapsody/issues/420)) ([61c0263](https://github.com/makewhatis/rhapsody/commit/61c0263eae2bd4cea54e513d7f8213c7742e1194))
* **github:** scope credentials by repository owner (STUDIO-1804) ([#393](https://github.com/makewhatis/rhapsody/issues/393)) ([5597cdf](https://github.com/makewhatis/rhapsody/commit/5597cdfc149e026ffe272449699bba2aed9765f4))
* **orchestrator:** apply teams.yaml routing live and add Settings Models (STUDIO-1976) ([#400](https://github.com/makewhatis/rhapsody/issues/400)) ([c3a253d](https://github.com/makewhatis/rhapsody/commit/c3a253d2ccf1d3369ec07d33e2983f62231405e1))
* **orchestrator:** clean up Docker containers and networks runs leave behind (STUDIO-2316) ([#414](https://github.com/makewhatis/rhapsody/issues/414)) ([18bfda2](https://github.com/makewhatis/rhapsody/commit/18bfda258d9cf27e032fe1afe2fd87afc12969ba))
* **orchestrator:** daemon-owned per-run scratch dirs with a janitor and disk guard (STUDIO-1993) ([#401](https://github.com/makewhatis/rhapsody/issues/401)) ([8b0b902](https://github.com/makewhatis/rhapsody/commit/8b0b9025666de42d08ac8b69e2c2ea258d0fda7e))
* **orchestrator:** first-class 1Password service-account credentials for agent runs (STUDIO-1584) ([#385](https://github.com/makewhatis/rhapsody/issues/385)) ([2b8cba4](https://github.com/makewhatis/rhapsody/commit/2b8cba43453b6c5063502ef5c7527fcfcc2967e8))
* **orchestrator:** widen per-repository landing lines (STUDIO-2140) ([#410](https://github.com/makewhatis/rhapsody/issues/410)) ([c63fcdb](https://github.com/makewhatis/rhapsody/commit/c63fcdb0ae747cd36ba674b4a445b08ae81e7730))


### Bug Fixes

* **agent:** relaunch the opencode executor when its reserved port is taken (STUDIO-1913) ([#398](https://github.com/makewhatis/rhapsody/issues/398)) ([8727a21](https://github.com/makewhatis/rhapsody/commit/8727a217ef6d3079933264d04426c18d41fdf6b1))
* **orchestrator:** adopt a ticket whose only watch rows are for a closed pull request (STUDIO-1912) ([#397](https://github.com/makewhatis/rhapsody/issues/397)) ([eed7735](https://github.com/makewhatis/rhapsody/commit/eed77352393f0c8506aca88b73aac64ad5f5a767))
* **orchestrator:** adopt a ticket's second pull request on a suffixed branch (STUDIO-1839) ([#395](https://github.com/makewhatis/rhapsody/issues/395)) ([4d43bdb](https://github.com/makewhatis/rhapsody/commit/4d43bdbdc8742a5b469fffbcdb0c4a2781af188f))
* **orchestrator:** cut redundant Teams memory prefetch recalls (STUDIO-2169) ([#412](https://github.com/makewhatis/rhapsody/issues/412)) ([218d8a0](https://github.com/makewhatis/rhapsody/commit/218d8a0768407c8a55ba180253816aacf5fee559))
* **orchestrator:** discover cross-repo companion pull requests (STUDIO-1691) ([#388](https://github.com/makewhatis/rhapsody/issues/388)) ([edd0716](https://github.com/makewhatis/rhapsody/commit/edd07162da26443093dcefe79c2efeeda33937da))
* **orchestrator:** honor explicit handoffs and release false blockers (STUDIO-2085) ([#405](https://github.com/makewhatis/rhapsody/issues/405)) ([9b3d647](https://github.com/makewhatis/rhapsody/commit/9b3d64720a93c3c43ad69093ed0bd4d61dfef3dc))
* **orchestrator:** persist unrelated CI reruns and expose flakes (STUDIO-2136) ([#408](https://github.com/makewhatis/rhapsody/issues/408)) ([24891df](https://github.com/makewhatis/rhapsody/commit/24891df7374b95bacfc50f5a53f5e6a18dd0e3b6))
* **orchestrator:** prove a no-op rebase from the local mirror, not the compare API (STUDIO-1672) ([#389](https://github.com/makewhatis/rhapsody/issues/389)) ([23846fe](https://github.com/makewhatis/rhapsody/commit/23846fec7371ec9805ae91c77261c02176540b17))
* **orchestrator:** put a declared HANDOFF's pull request in the review watch set at run exit (STUDIO-1915) ([#399](https://github.com/makewhatis/rhapsody/issues/399)) ([6519f8f](https://github.com/makewhatis/rhapsody/commit/6519f8fa223560ed0d8d9f7cc6bf839b40bb87bb))
* **orchestrator:** re-dispatch unread mid-run summonses (STUDIO-1835) ([#394](https://github.com/makewhatis/rhapsody/issues/394)) ([1274758](https://github.com/makewhatis/rhapsody/commit/12747584a1c5ce73f304392293652e740f1109bc))
* **orchestrator:** reconcile holds after project moves (STUDIO-2374) ([#419](https://github.com/makewhatis/rhapsody/issues/419)) ([5702ea6](https://github.com/makewhatis/rhapsody/commit/5702ea6b957b2f018a2a0d7619aa6f4145cd30ab))
* **orchestrator:** reconcile terminal human holds with bounded retries (STUDIO-2365) ([#417](https://github.com/makewhatis/rhapsody/issues/417)) ([05d3b74](https://github.com/makewhatis/rhapsody/commit/05d3b7463b59fe6b34fd33763780554967cc80bc))
* **orchestrator:** recover bounded lead memory recalls and expose health (STUDIO-2012) ([#404](https://github.com/makewhatis/rhapsody/issues/404)) ([ca2f6b0](https://github.com/makewhatis/rhapsody/commit/ca2f6b08da15c422d2fb53613fc05c11cbc6f5d5))
* **orchestrator:** report and release token-ceiling ticket holds (STUDIO-2372) ([#418](https://github.com/makewhatis/rhapsody/issues/418)) ([f40cb94](https://github.com/makewhatis/rhapsody/commit/f40cb9401b2aa76a6886f501006e3e22bbd2a2a7))
* **orchestrator:** report the real dispatch refusal and hold a missing model (STUDIO-1998) ([#403](https://github.com/makewhatis/rhapsody/issues/403)) ([fbeb5e4](https://github.com/makewhatis/rhapsody/commit/fbeb5e4ff31c8ec3d15907a1362d7021f404fcee))
* **orchestrator:** respect human-held draft pull requests (STUDIO-2207) ([#413](https://github.com/makewhatis/rhapsody/issues/413)) ([1efe4af](https://github.com/makewhatis/rhapsody/commit/1efe4af74c3da936ff80a010141a828110cab8e5))
* **orchestrator:** respect per-PR operator holds (STUDIO-2397) ([#421](https://github.com/makewhatis/rhapsody/issues/421)) ([55c161c](https://github.com/makewhatis/rhapsody/commit/55c161c1c1db1a997ec901c76d37290bf3ea01e3))
* **orchestrator:** route CI failures when no checks are required (STUDIO-2094) ([#406](https://github.com/makewhatis/rhapsody/issues/406)) ([88c0091](https://github.com/makewhatis/rhapsody/commit/88c0091e94671b518a204899c2008436f1a6c64d))
* **orchestrator:** route completed CI failures incrementally (STUDIO-2348) ([#415](https://github.com/makewhatis/rhapsody/issues/415)) ([cfc13cd](https://github.com/makewhatis/rhapsody/commit/cfc13cdcdd7b622e905a32766e37604be0b40531))
* **orchestrator:** route red required CI back to its author (STUDIO-1994) ([#402](https://github.com/makewhatis/rhapsody/issues/402)) ([dad5802](https://github.com/makewhatis/rhapsody/commit/dad58028dbdccb09c966ee3e3690498fefcf24c5))
* **orchestrator:** run on the resolved selection, not the routed profile (STUDIO-1602) ([#387](https://github.com/makewhatis/rhapsody/issues/387)) ([27ae2af](https://github.com/makewhatis/rhapsody/commit/27ae2af32e4a66c141ee7cb17e9337f9efe4d094))
* **orchestrator:** serialize strict repository landing updates (STUDIO-2126) ([#407](https://github.com/makewhatis/rhapsody/issues/407)) ([7c24665](https://github.com/makewhatis/rhapsody/commit/7c246657b3a7d78f1413f2cc36a2044a725b14f4))
* **orchestrator:** stop redundant manager review retries (STUDIO-1801) ([#392](https://github.com/makewhatis/rhapsody/issues/392)) ([d8820fb](https://github.com/makewhatis/rhapsody/commit/d8820fb32360ca8ecf3fd984953f0078cf9c91a7))
* **orchestrator:** unblock unstable landing-line fronts (STUDIO-2137) ([#409](https://github.com/makewhatis/rhapsody/issues/409)) ([03501e5](https://github.com/makewhatis/rhapsody/commit/03501e5edc13fbfe9c18b44a10b0314a46d503bb))
* **orchestrator:** yield unready landing turns without losing FIFO priority (STUDIO-2353) ([#416](https://github.com/makewhatis/rhapsody/issues/416)) ([68c327c](https://github.com/makewhatis/rhapsody/commit/68c327c9a772effd710fc0c42ea174fb4c2782fc))
* **review:** expose profile eligibility and preserve profile-less reviews (STUDIO-1766) ([#391](https://github.com/makewhatis/rhapsody/issues/391)) ([8e53ba6](https://github.com/makewhatis/rhapsody/commit/8e53ba6de48edc2fa00f4c389b618aa35f3aff76))
* **review:** require code profiles for non-UI reviews (STUDIO-1305) ([#390](https://github.com/makewhatis/rhapsody/issues/390)) ([1ac6991](https://github.com/makewhatis/rhapsody/commit/1ac6991d20086d7268de1d6f8cd6e26e72020501))
* **tracker:** budget Linear requests and retry rate-limited completions (STUDIO-1896) ([#396](https://github.com/makewhatis/rhapsody/issues/396)) ([041bcd7](https://github.com/makewhatis/rhapsody/commit/041bcd7dde1f1f2fced5fd6dd932e9bba121ebe1))

## [0.3.8](https://github.com/makewhatis/rhapsody/compare/v0.3.7...v0.3.8) (2026-10-24)


### Features

* **orchestrator:** a pluggable one-way notification backend (STUDIO-1504) ([#380](https://github.com/makewhatis/rhapsody/issues/380)) ([297ebdc](https://github.com/makewhatis/rhapsody/commit/297ebdc25d3db97e9642fd0808eae5053ef743a7))
* **orchestrator:** re-engage a parked ticket on a summons and attribute a Linear comment (STUDIO-1502) ([#381](https://github.com/makewhatis/rhapsody/issues/381)) ([2be1605](https://github.com/makewhatis/rhapsody/commit/2be1605b5f0a175eb2575e338cace207fbb8fcd4))
* **orchestrator:** run the terminal-workspace cleanup periodically (STUDIO-1520) ([#384](https://github.com/makewhatis/rhapsody/issues/384)) ([f71a60e](https://github.com/makewhatis/rhapsody/commit/f71a60eb92af590ccfcabe82a4e957440c04243b))


### Bug Fixes

* **docker:** float Debian security revisions in the investigate image (STUDIO-1498) ([#377](https://github.com/makewhatis/rhapsody/issues/377)) ([aabff23](https://github.com/makewhatis/rhapsody/commit/aabff2350e709e5254574047a6efec3e3bb90991))
* **orchestrator:** a handoff with no pull request must not park its ticket in review (STUDIO-1497) ([#379](https://github.com/makewhatis/rhapsody/issues/379)) ([27bddb9](https://github.com/makewhatis/rhapsody/commit/27bddb9b76359cc931df1a59c1fc0379a7893908))
* **orchestrator:** route a conflicted pull request back even when it is parked or a draft (STUDIO-1511) ([#383](https://github.com/makewhatis/rhapsody/issues/383)) ([4447cce](https://github.com/makewhatis/rhapsody/commit/4447ccecac5d40eabd21f5e53a41c9dc9ee546d5))

## [0.3.7](https://github.com/makewhatis/rhapsody/compare/v0.3.6...v0.3.7) (2026-10-22)


### Features

* **agent,orchestrator:** validate harness capabilities and refuse honestly (STUDIO-978) ([#214](https://github.com/makewhatis/rhapsody/issues/214)) ([91b71fe](https://github.com/makewhatis/rhapsody/commit/91b71fef4f88ea8012872ef0aedc1796ad312715))
* **agent:** add move-only dispatch ownership and immutable launch context (STUDIO-1000) ([#248](https://github.com/makewhatis/rhapsody/issues/248)) ([9eca320](https://github.com/makewhatis/rhapsody/commit/9eca320c53426e1d4eab62a17620047086e50150))
* **agent:** isolate OpenCode manager sessions (STUDIO-1120) ([#292](https://github.com/makewhatis/rhapsody/issues/292)) ([ce3456b](https://github.com/makewhatis/rhapsody/commit/ce3456bdd7efcd5a34b4c168f8144989d913c25b))
* **agent:** materialize isolated broker-managed OpenCode sessions (STUDIO-1001) ([#255](https://github.com/makewhatis/rhapsody/issues/255)) ([0d0cc86](https://github.com/makewhatis/rhapsody/commit/0d0cc864f3e8d51ecaf07cf441ab4e456a37352a))
* **agent:** pin the OpenCode broker fixtures and add the managed version probe (STUDIO-995) ([#212](https://github.com/makewhatis/rhapsody/issues/212)) ([3b50b85](https://github.com/makewhatis/rhapsody/commit/3b50b85f04fc98ef1ff035972e6f89572d12bbf9))
* **agent:** resume a cut-off OpenCode session on retry (STUDIO-1043) ([#263](https://github.com/makewhatis/rhapsody/issues/263)) ([3b955c1](https://github.com/makewhatis/rhapsody/commit/3b955c101322f25ced9a3a9e8cdd75eda2f8a133))
* **config:** add provider config, runtime types, and adapter registry (STUDIO-984) ([#222](https://github.com/makewhatis/rhapsody/issues/222)) ([e4df356](https://github.com/makewhatis/rhapsody/commit/e4df356574497749d6e38a42cc236944c604ca52))
* **config:** add provider selection fields to Teams, manager, review, and labels (STUDIO-985) ([#235](https://github.com/makewhatis/rhapsody/issues/235)) ([f15b648](https://github.com/makewhatis/rhapsody/commit/f15b648ab6479072fcbdae6451278e88b0ce44e1))
* **config:** add the built-in manager identity, its bank, rules and run keys (STUDIO-1013) ([#274](https://github.com/makewhatis/rhapsody/issues/274)) ([dd743c7](https://github.com/makewhatis/rhapsody/commit/dd743c7f81518b6af847e3d564d9a4af59dd6eb2))
* **console:** show source transcript clocks, durations and idle gaps (STUDIO-1154) ([#314](https://github.com/makewhatis/rhapsody/issues/314)) ([7b2c678](https://github.com/makewhatis/rhapsody/commit/7b2c678b8ede776240ea947ba0d0ab007aabf566))
* **credential-ipc:** add the shared bound credential abstraction (STUDIO-983) ([#221](https://github.com/makewhatis/rhapsody/issues/221)) ([aa67082](https://github.com/makewhatis/rhapsody/commit/aa670823616aa4a68e6a2f345a128bc7a56f8058))
* **desktop,rhapsodyd:** select and implement authenticated credential IPC (STUDIO-981) ([#213](https://github.com/makewhatis/rhapsody/issues/213)) ([56f3bc4](https://github.com/makewhatis/rhapsody/commit/56f3bc4cd60d0b3d69fe2867a03a32329208f45b))
* **desktop:** add secure provider credential commands (STUDIO-991) ([#252](https://github.com/makewhatis/rhapsody/issues/252)) ([0f8711e](https://github.com/makewhatis/rhapsody/commit/0f8711e2dc070bd26b2c22622f1db231a7975825))
* **desktop:** wire the supervisor to the credential bootstrap (STUDIO-1035) ([#254](https://github.com/makewhatis/rhapsody/issues/254)) ([0b5be4d](https://github.com/makewhatis/rhapsody/commit/0b5be4dab900c1fb95934e0ccc7adf3d1b0b83a0))
* **httpapi:** guard every loopback operator mutation against browser-origin abuse (STUDIO-982) ([#220](https://github.com/makewhatis/rhapsody/issues/220)) ([d1b89be](https://github.com/makewhatis/rhapsody/commit/d1b89bec60bb4253de8c95625bc12be30e74e591))
* **landing:** add contract parser and check runners (STUDIO-1248) ([#333](https://github.com/makewhatis/rhapsody/issues/333)) ([008c7c7](https://github.com/makewhatis/rhapsody/commit/008c7c78aee563d2effd6ccd1ea67c84c3bc1037))
* **landing:** add read-only acceptance, operator API and badges (STUDIO-1252) ([#340](https://github.com/makewhatis/rhapsody/issues/340)) ([db815e5](https://github.com/makewhatis/rhapsody/commit/db815e517f41776c1f392ba454cc4346b87a849c))
* **landing:** revert failed deployments and reopen their tickets (STUDIO-1250) ([#338](https://github.com/makewhatis/rhapsody/issues/338)) ([82655b0](https://github.com/makewhatis/rhapsody/commit/82655b0659a7e88e1f359a63a4ec48edf46f17d5))
* **lead:** add daily digest, pages and operator overrules (STUDIO-1138) ([#307](https://github.com/makewhatis/rhapsody/issues/307)) ([0123f41](https://github.com/makewhatis/rhapsody/commit/0123f41c73367f08716576c294f21e896e079e6c))
* **lead:** switch self-tested harnesses at runtime (STUDIO-1157) ([#316](https://github.com/makewhatis/rhapsody/issues/316)) ([3c30d2a](https://github.com/makewhatis/rhapsody/commit/3c30d2aa2eceb2acea2dc58513c61211ea33d569))
* **limits:** probe idle Claude subscription usage through the CLI (STUDIO-1269) ([#349](https://github.com/makewhatis/rhapsody/issues/349)) ([d337a21](https://github.com/makewhatis/rhapsody/commit/d337a2117da09694e19d140f550dd4021e0d6abd))
* **limits:** surface account usage and handoff reports (STUDIO-1128) ([#303](https://github.com/makewhatis/rhapsody/issues/303)) ([2ad96f3](https://github.com/makewhatis/rhapsody/commit/2ad96f304682bf55a6ab6f70a63ae401db777893))
* **manager:** add a disposable investigation sandbox (STUDIO-1135) ([#300](https://github.com/makewhatis/rhapsody/issues/300)) ([2f652a4](https://github.com/makewhatis/rhapsody/commit/2f652a4e5f3c0b26f0268e2252d3dc93ccdecdf9))
* **manager:** add the manager run's isolated startup, MCP role, evidence log and self-test (STUDIO-1014) ([#276](https://github.com/makewhatis/rhapsody/issues/276)) ([e660809](https://github.com/makewhatis/rhapsody/commit/e660809c0061feaef11e39e68c25e55112a47a76))
* **manager:** decide account-limit judgment calls (STUDIO-1127) ([#304](https://github.com/makewhatis/rhapsody/issues/304)) ([1711dd0](https://github.com/makewhatis/rhapsody/commit/1711dd0ef927338daa2e5c27de3bf8e5fa351b8b))
* **manager:** prove OpenCode manager isolation with a self-test (STUDIO-1121) ([#294](https://github.com/makewhatis/rhapsody/issues/294)) ([491397f](https://github.com/makewhatis/rhapsody/commit/491397f1874b4e120574f63eb27772cdc0aa395c))
* **manager:** read commissioned findings and Linear documents (STUDIO-1146) ([#312](https://github.com/makewhatis/rhapsody/issues/312)) ([f981196](https://github.com/makewhatis/rhapsody/commit/f98119665d944d11ad5e3c62dc1f9e377775cada))
* **manager:** recall operator preferences for lead decisions (STUDIO-1137) ([#306](https://github.com/makewhatis/rhapsody/issues/306)) ([52d5038](https://github.com/makewhatis/rhapsody/commit/52d50383746fb50cfad5786748b7608fab8171c4))
* **orchestrator,desktop:** hold a runaway review loop and notify the operator (STUDIO-1026) ([#232](https://github.com/makewhatis/rhapsody/issues/232)) ([6d536e6](https://github.com/makewhatis/rhapsody/commit/6d536e64a1ea5a1f1499fdb5a7f2d5522a2047c0))
* **orchestrator:** add asynchronous prepared dispatch and zero-turn refusals (STUDIO-988) ([#218](https://github.com/makewhatis/rhapsody/issues/218)) ([2d88048](https://github.com/makewhatis/rhapsody/commit/2d880482d896420417504fe219e7e21514b8b31e))
* **orchestrator:** add identity fallback engines (STUDIO-1125) ([#295](https://github.com/makewhatis/rhapsody/issues/295)) ([8941258](https://github.com/makewhatis/rhapsody/commit/894125870d82d076be275c34d28850c1076e2cf2))
* **orchestrator:** add ordered manager harness fallback and provenance (STUDIO-1119) ([#293](https://github.com/makewhatis/rhapsody/issues/293)) ([8dbeb1c](https://github.com/makewhatis/rhapsody/commit/8dbeb1cd90cd86ae7fc545b13fc93fef9286a4cf))
* **orchestrator:** add the manager approval record and pre-merge recheck (STUDIO-1011) ([#247](https://github.com/makewhatis/rhapsody/issues/247)) ([3d11b7a](https://github.com/makewhatis/rhapsody/commit/3d11b7aed8fd9059efd7b8329d4f55928d2f09da))
* **orchestrator:** add the manager run kind, its isolated launch and the startup self-test (STUDIO-1049) ([#277](https://github.com/makewhatis/rhapsody/issues/277)) ([b21f6ff](https://github.com/makewhatis/rhapsody/commit/b21f6ff03e734c9920c33d02adf43fba6ab1b773))
* **orchestrator:** add the pure manager decision contract (STUDIO-1010) ([#245](https://github.com/makewhatis/rhapsody/issues/245)) ([1cdc199](https://github.com/makewhatis/rhapsody/commit/1cdc199a2e98a7c302488f4896c36170fd9e2d5b))
* **orchestrator:** add the pure provider selection resolver (STUDIO-986) ([#240](https://github.com/makewhatis/rhapsody/issues/240)) ([f74d2fe](https://github.com/makewhatis/rhapsody/commit/f74d2fe19c0b0eb552bf2f8df8939cc39c966544))
* **orchestrator:** add the review evidence ledger (STUDIO-1009) ([#242](https://github.com/makewhatis/rhapsody/issues/242)) ([2998c57](https://github.com/makewhatis/rhapsody/commit/2998c57fa072fc8bf5279fb6ad52c934b80067d1))
* **orchestrator:** apply a manager decision behind one activation transaction (STUDIO-1016) ([#279](https://github.com/makewhatis/rhapsody/issues/279)) ([04c4f1d](https://github.com/makewhatis/rhapsody/commit/04c4f1dfc14a528c4cd1fbd328ed6586f526dc7c))
* **orchestrator:** dispatch through prepared broker custody (STUDIO-1002) ([#264](https://github.com/makewhatis/rhapsody/issues/264)) ([dce3771](https://github.com/makewhatis/rhapsody/commit/dce37714c288c14fe7631844e9d5c5b4be06751d))
* **orchestrator:** enforce daily USD budgets with model prices (STUDIO-1124) ([#298](https://github.com/makewhatis/rhapsody/issues/298)) ([7008dcd](https://github.com/makewhatis/rhapsody/commit/7008dcda092e1537f60c81c5c2d00b858fc41665))
* **orchestrator:** execute guarded tech-lead decisions (STUDIO-1136) ([#305](https://github.com/makewhatis/rhapsody/issues/305)) ([470e0f2](https://github.com/makewhatis/rhapsody/commit/470e0f20b9c4d994e7756fe60ffbbf8dda796504))
* **orchestrator:** gate post-threshold review rounds under manager exchange authorizations (STUDIO-1012) ([#246](https://github.com/makewhatis/rhapsody/issues/246)) ([b3213ae](https://github.com/makewhatis/rhapsody/commit/b3213ae28308ae0fbd85f065e2131d9680699948))
* **orchestrator:** hand off and resume work at account limits (STUDIO-1126) ([#302](https://github.com/makewhatis/rhapsody/issues/302)) ([8d771fd](https://github.com/makewhatis/rhapsody/commit/8d771fd35437ccd208a74772855875a8e24e6290))
* **orchestrator:** keep advise and act modes apart (STUDIO-1018) ([#281](https://github.com/makewhatis/rhapsody/issues/281)) ([3c55737](https://github.com/makewhatis/rhapsody/commit/3c557376c662819b68e30c7a21558d87a0cf6dfa))
* **orchestrator:** observe account limits and expose the ledger (STUDIO-1123) ([#297](https://github.com/makewhatis/rhapsody/issues/297)) ([58346dc](https://github.com/makewhatis/rhapsody/commit/58346dc74fc3d5523e2a947a67efbcfd51706ea4))
* **orchestrator:** put the origin ticket's description in the review prompt (STUDIO-1034) ([#251](https://github.com/makewhatis/rhapsody/issues/251)) ([9a94a05](https://github.com/makewhatis/rhapsody/commit/9a94a05bfaab2f321e0bd3069fa22994bc6609db))
* **orchestrator:** queue blocked work for the tech lead (STUDIO-1134) ([#299](https://github.com/makewhatis/rhapsody/issues/299)) ([46204d0](https://github.com/makewhatis/rhapsody/commit/46204d0524bf5e5b15c751f6ea8d174d1530c73c))
* **orchestrator:** record structured review findings with a conservative fallback (STUDIO-1008) ([#237](https://github.com/makewhatis/rhapsody/issues/237)) ([93bda15](https://github.com/makewhatis/rhapsody/commit/93bda157ac249bc7de4d9bca33d237fd432bca67))
* **orchestrator:** resume a held ticket from its job page (STUDIO-1053) ([#288](https://github.com/makewhatis/rhapsody/issues/288)) ([ea1dba1](https://github.com/makewhatis/rhapsody/commit/ea1dba14e0e2a3af2749e9cb51d7b5c92da51e07))
* **orchestrator:** route review stalls to the manager's intervention lifecycle (STUDIO-1015) ([#278](https://github.com/makewhatis/rhapsody/issues/278)) ([3843f48](https://github.com/makewhatis/rhapsody/commit/3843f48e635c9789637c9ac616ef41a61902f611))
* **orchestrator:** run manager selection through shared provider preparation (STUDIO-989) ([#269](https://github.com/makewhatis/rhapsody/issues/269)) ([e780ae4](https://github.com/makewhatis/rhapsody/commit/e780ae416b9657a0b661205ebfada421f96a9d2b))
* **orchestrator:** verify merged changes through landing (STUDIO-1249) ([#335](https://github.com/makewhatis/rhapsody/issues/335)) ([b5b8f80](https://github.com/makewhatis/rhapsody/commit/b5b8f80df075e40fc5c644687b0b733dbe9f80dc))
* **orchestrator:** wake the author from a durable manager obligation (STUDIO-1017) ([#280](https://github.com/makewhatis/rhapsody/issues/280)) ([76935c0](https://github.com/makewhatis/rhapsody/commit/76935c076254cf8a0503bdffc4de8c23170c5bb1))
* **provider-broker:** add broker core, capability registry, and turn receipts (STUDIO-996) ([#210](https://github.com/makewhatis/rhapsody/issues/210)) ([e59726f](https://github.com/makewhatis/rhapsody/commit/e59726f24f9d3d5205916577f6cd29b527ee6fb4))
* **provider-broker:** add ledger, reservations, and budget enforcement (STUDIO-998) ([#230](https://github.com/makewhatis/rhapsody/issues/230)) ([6dede77](https://github.com/makewhatis/rhapsody/commit/6dede77b3d33adb63e34a259958abf7a35f5c54f))
* **provider-broker:** add the private OpenAI-compatible loopback adapter (STUDIO-997) ([#223](https://github.com/makewhatis/rhapsody/issues/223)) ([95131da](https://github.com/makewhatis/rhapsody/commit/95131dabfa043f1a8dd5f43fe602ee221d18b948))
* **provider-broker:** surface closed broker diagnostics and harden the PB8 gates (STUDIO-1003) ([#271](https://github.com/makewhatis/rhapsody/issues/271)) ([395baf8](https://github.com/makewhatis/rhapsody/commit/395baf861a32388aa20fdb533deb5074f38f662f))
* **providers:** add provider status and model catalog APIs (STUDIO-990) ([#250](https://github.com/makewhatis/rhapsody/issues/250)) ([30b37a3](https://github.com/makewhatis/rhapsody/commit/30b37a33c4304e66a9aa4600d4e05b8fe84d4eb1))
* **rhapsodyd:** add migration diagnostics and the cross-lane release matrix (STUDIO-994) ([#275](https://github.com/makewhatis/rhapsody/issues/275)) ([de4af6c](https://github.com/makewhatis/rhapsody/commit/de4af6c3a0b110c3cd05e38f280ddd3b923c1279))
* **rhapsodyd:** bind, supervise, and drain the provider broker (STUDIO-999) ([#244](https://github.com/makewhatis/rhapsody/issues/244)) ([9ec36d4](https://github.com/makewhatis/rhapsody/commit/9ec36d4173c0147c7b3b59d153696f8c1be9db99))
* **store:** persist a durable UTC-day brokered provider budget (STUDIO-979) ([#270](https://github.com/makewhatis/rhapsody/issues/270)) ([bfc70f4](https://github.com/makewhatis/rhapsody/commit/bfc70f4e6a8317c3ef3531e9c9947fad15c75dce))
* **store:** persist provider origin and broker usage provenance (STUDIO-987) ([#243](https://github.com/makewhatis/rhapsody/issues/243)) ([3512354](https://github.com/makewhatis/rhapsody/commit/3512354eb8b787448c859724feda51247a30978b))
* **teams:** add a shared team memory bank (STUDIO-1040) ([#259](https://github.com/makewhatis/rhapsody/issues/259)) ([200b75a](https://github.com/makewhatis/rhapsody/commit/200b75a074735611dfd221031393e1a6e36e1913))
* **teams:** expose provider selection in teams show, settings and skills (STUDIO-993) ([#273](https://github.com/makewhatis/rhapsody/issues/273)) ([2312e0e](https://github.com/makewhatis/rhapsody/commit/2312e0e66f0674345208948d82d392df05009467))
* **web:** add the provider registry and model-selection Settings surface (STUDIO-992) ([#253](https://github.com/makewhatis/rhapsody/issues/253)) ([e334c3a](https://github.com/makewhatis/rhapsody/commit/e334c3a841b7681b114a6294322bf78551f14e86))
* **web:** author providers from Settings with presets (STUDIO-1048) ([#272](https://github.com/makewhatis/rhapsody/issues/272)) ([8123605](https://github.com/makewhatis/rhapsody/commit/812360537a0c5b505ba775079d6f318aea15301d))
* **web:** colour the run detail's review strip by each round's verdict (STUDIO-1020) ([#224](https://github.com/makewhatis/rhapsody/issues/224)) ([3ae92e6](https://github.com/makewhatis/rhapsody/commit/3ae92e63e4b99d5196d0c8498f6aecdaf4048a7d))


### Bug Fixes

* **agent:** disable every manager built-in with --tools "" (STUDIO-1117) ([#289](https://github.com/makewhatis/rhapsody/issues/289)) ([ae4d6cc](https://github.com/makewhatis/rhapsody/commit/ae4d6cc9d9d2d55048e6a211fd02c53911e4d89e))
* **agent:** harden opencode state directory permissions ([#211](https://github.com/makewhatis/rhapsody/issues/211)) ([cdcd3b6](https://github.com/makewhatis/rhapsody/commit/cdcd3b6bccf4851c32f5184d9b2282fa4e6adadd))
* **agent:** keep long Claude generations alive with partial output (STUDIO-1285) ([#352](https://github.com/makewhatis/rhapsody/issues/352)) ([fa9de05](https://github.com/makewhatis/rhapsody/commit/fa9de05cb0013ff73d4f36272c9f1a16c8c982cc))
* **agent:** re-seed opencode logins on resume and stop retrying a rejected one (STUDIO-1118) ([#291](https://github.com/makewhatis/rhapsody/issues/291)) ([9b5b6d5](https://github.com/makewhatis/rhapsody/commit/9b5b6d55671bf6bb60285c6517dfd08d41412100))
* **agent:** recognize a no-statusCode token-refresh 401 as a rejected login (STUDIO-1373) ([#356](https://github.com/makewhatis/rhapsody/issues/356)) ([b2ebe82](https://github.com/makewhatis/rhapsody/commit/b2ebe82e960587b19b9c5ff5f25d43a660353085))
* **agent:** refuse dispatch when a harness CLI version is unsupported (STUDIO-1468) ([#375](https://github.com/makewhatis/rhapsody/issues/375)) ([adc111e](https://github.com/makewhatis/rhapsody/commit/adc111e68f51f6da2216a940b11d7d3249c33134))
* **agent:** stop opencode resumes re-sending an unchanged prompt (STUDIO-1374) ([#357](https://github.com/makewhatis/rhapsody/issues/357)) ([cc619d2](https://github.com/makewhatis/rhapsody/commit/cc619d25ca11dd96ff8048f73b645726671c3c77))
* **ci:** bound hung tests and clean up test children (STUDIO-1147) ([#313](https://github.com/makewhatis/rhapsody/issues/313)) ([cc81ad7](https://github.com/makewhatis/rhapsody/commit/cc81ad7c72e4a93e19c21e78d930ee9f8dce22d4))
* **ci:** stop Mac runner install-action checksum flakes (STUDIO-1174) ([#322](https://github.com/makewhatis/rhapsody/issues/322)) ([3fee104](https://github.com/makewhatis/rhapsody/commit/3fee1047f389307d8ea8a4948e523aeea0a55304))
* **claude:** bound cleanup after terminal results (STUDIO-1231) ([#332](https://github.com/makewhatis/rhapsody/issues/332)) ([8e67f71](https://github.com/makewhatis/rhapsody/commit/8e67f7116961fd8490bd01c11f32c90e01a639b4))
* **config:** hash the effective capability lifetime into the provider reload revision (STUDIO-1027) ([#233](https://github.com/makewhatis/rhapsody/issues/233)) ([0a9909d](https://github.com/makewhatis/rhapsody/commit/0a9909def3fbb58ada776d57f03b6d80501a836d))
* **config:** list world facts in the hindsight browse view (STUDIO-1037) ([#257](https://github.com/makewhatis/rhapsody/issues/257)) ([5fa8a6e](https://github.com/makewhatis/rhapsody/commit/5fa8a6e103b02f0ce58ec4156ebac3c2129e80cd))
* **config:** recall world facts and retain asynchronously on hindsight (STUDIO-1036) ([#256](https://github.com/makewhatis/rhapsody/issues/256)) ([226a107](https://github.com/makewhatis/rhapsody/commit/226a107a6a1dff9a536e90daafc68160fec7e567))
* **console:** give operator notices a shared centre and read state (STUDIO-1145) ([#311](https://github.com/makewhatis/rhapsody/issues/311)) ([bd0dba3](https://github.com/makewhatis/rhapsody/commit/bd0dba351e09d05a99f49003327ac16f2e3bfa9d))
* **console:** show the actual paged raw transcript (STUDIO-1155) ([#315](https://github.com/makewhatis/rhapsody/issues/315)) ([9a3cf31](https://github.com/makewhatis/rhapsody/commit/9a3cf31141e7a391082f4caa248864055044a89d))
* **desktop:** bound the quit's final teardown on the wall clock (STUDIO-1116) ([#290](https://github.com/makewhatis/rhapsody/issues/290)) ([c6cf294](https://github.com/makewhatis/rhapsody/commit/c6cf2947f64d95800f708ce800c7b8f6bf65399e))
* **desktop:** stop the sidecar independently of the runtime on quit (STUDIO-1268) ([#347](https://github.com/makewhatis/rhapsody/issues/347)) ([811a29b](https://github.com/makewhatis/rhapsody/commit/811a29b8be29c37c5119fa924133ba8b7a17c9d3))
* **desktop:** vouch for the app webview's originless write in the operator proxy (STUDIO-1044) ([#262](https://github.com/makewhatis/rhapsody/issues/262)) ([ee4d770](https://github.com/makewhatis/rhapsody/commit/ee4d770da40aca23681ca2c2aefab991c8da8d57))
* **httpapi:** let a ticketless manager/lead run read its own outcome (STUDIO-1343) ([#355](https://github.com/makewhatis/rhapsody/issues/355)) ([7f19e1b](https://github.com/makewhatis/rhapsody/commit/7f19e1b2fe4b89fd4e844265c91778b779f69df3))
* **limits:** probe the real ChatGPT plan at boot and while work waits (STUDIO-1143) ([#309](https://github.com/makewhatis/rhapsody/issues/309)) ([de1fac7](https://github.com/makewhatis/rhapsody/commit/de1fac7d0d21cce74eb45d7e9f36d5d04ce2071e))
* **manager:** recover boot canaries and use current Claude credentials (STUDIO-1139) ([#301](https://github.com/makewhatis/rhapsody/issues/301)) ([6a720ce](https://github.com/makewhatis/rhapsody/commit/6a720ce3a8a52671d0c443e3ae183d1b21cc716d))
* **mcp:** restore operator messaging when SYMPHONY_RUN_ID is unset (STUDIO-1470) ([#373](https://github.com/makewhatis/rhapsody/issues/373)) ([2928dfb](https://github.com/makewhatis/rhapsody/commit/2928dfb67c5bcd652e0e298e7eedbdd4e5724679))
* **mcp:** scope worker messages and preserve agent origin (STUDIO-1414) ([#362](https://github.com/makewhatis/rhapsody/issues/362)) ([f4e396b](https://github.com/makewhatis/rhapsody/commit/f4e396b2d769085d14003d7a99a8addab787468b))
* **memory:** allow slow recalls and restore project prefetch (STUDIO-1253) ([#334](https://github.com/makewhatis/rhapsody/issues/334)) ([ec2a27d](https://github.com/makewhatis/rhapsody/commit/ec2a27dba79e18dcf3abfa80ef88af3cc1d7b5da))
* **orchestrator:** carry a verdict across a patch-preserving head move (STUDIO-977) ([#219](https://github.com/makewhatis/rhapsody/issues/219)) ([b9e3d92](https://github.com/makewhatis/rhapsody/commit/b9e3d9224a7e659efc25c6eb8ed5085047b5b092))
* **orchestrator:** carry review verdicts in completion comments (STUDIO-1175) ([#321](https://github.com/makewhatis/rhapsody/issues/321)) ([a091512](https://github.com/makewhatis/rhapsody/commit/a0915127d2f6bcff90e97ea3ead2ca5bb46d6451))
* **orchestrator:** charge a review round for an exchange, not an author dispatch (STUDIO-1004) ([#216](https://github.com/makewhatis/rhapsody/issues/216)) ([ad0c819](https://github.com/makewhatis/rhapsody/commit/ad0c819d1c8263ea0052efc1c00a90eb2f9d4095))
* **orchestrator:** check lead admission before recall (STUDIO-1255) ([#339](https://github.com/makewhatis/rhapsody/issues/339)) ([fb24e5c](https://github.com/makewhatis/rhapsody/commit/fb24e5c53edb3eae750bc3651b987fa16f2812c8))
* **orchestrator:** close run-scoped lead commissions (STUDIO-1207) ([#327](https://github.com/makewhatis/rhapsody/issues/327)) ([036c50e](https://github.com/makewhatis/rhapsody/commit/036c50e6833f422f19e6ed170307ee6611db90d0))
* **orchestrator:** count only changes-requested rounds toward the breaker (STUDIO-1440) ([#368](https://github.com/makewhatis/rhapsody/issues/368)) ([6205158](https://github.com/makewhatis/rhapsody/commit/6205158c57b0845119f9ba9743558feae69a5019))
* **orchestrator:** count review verdicts separately from failed attempts (STUDIO-1129) ([#296](https://github.com/makewhatis/rhapsody/issues/296)) ([8d4fb85](https://github.com/makewhatis/rhapsody/commit/8d4fb8593b4798af1091b7a34cdb6a51d3787bc4))
* **orchestrator:** defer a review round while the author's run is live (STUDIO-1025) ([#231](https://github.com/makewhatis/rhapsody/issues/231)) ([35de0a5](https://github.com/makewhatis/rhapsody/commit/35de0a52789289b536ed844e7fdb3261226815d0))
* **orchestrator:** gate the shipped review divergence on the observed head (STUDIO-972) ([#284](https://github.com/makewhatis/rhapsody/issues/284)) ([64ade12](https://github.com/makewhatis/rhapsody/commit/64ade12f40ab14b1f6b0ea4b4c21525653c81724))
* **orchestrator:** give waiting retries first claim on freed slots (STUDIO-1263) ([#344](https://github.com/makewhatis/rhapsody/issues/344)) ([e4aa47b](https://github.com/makewhatis/rhapsody/commit/e4aa47bdde6b7754a6770281e7a44122524bf8a5))
* **orchestrator:** hold rejected credentials across tickets (STUDIO-1199) ([#326](https://github.com/makewhatis/rhapsody/issues/326)) ([8b12303](https://github.com/makewhatis/rhapsody/commit/8b1230303299ba6dea43920009d138921d9fdaec))
* **orchestrator:** keep a PR's reviewer across author handoffs (STUDIO-1046) ([#267](https://github.com/makewhatis/rhapsody/issues/267)) ([b0b8487](https://github.com/makewhatis/rhapsody/commit/b0b8487a4a5ccab8d804cb7913bf28e3bb3ba524))
* **orchestrator:** keep an approved row across a handoff re-introduction (STUDIO-1006) ([#226](https://github.com/makewhatis/rhapsody/issues/226)) ([d3a4cc9](https://github.com/makewhatis/rhapsody/commit/d3a4cc9635a3ba0b924298bee69b6a76cfe9f347))
* **orchestrator:** keep finished tickets out of subject parks (STUDIO-1158) ([#318](https://github.com/makewhatis/rhapsody/issues/318)) ([1865d45](https://github.com/makewhatis/rhapsody/commit/1865d45aa07fa11ce090e0cffe064b15bde02f28))
* **orchestrator:** keep silent tool waits alive (STUDIO-1208) ([#328](https://github.com/makewhatis/rhapsody/issues/328)) ([2b12bf6](https://github.com/makewhatis/rhapsody/commit/2b12bf6a91e8d17c7d1a182cc7dfe415f3d8119a))
* **orchestrator:** keep the origin ticket's acceptance section in a review prompt (STUDIO-1438) ([#365](https://github.com/makewhatis/rhapsody/issues/365)) ([c359e70](https://github.com/makewhatis/rhapsody/commit/c359e70af2d58781053645c206743962716bb13d))
* **orchestrator:** log the project-budget and per-state-limit skips (STUDIO-1437) ([#364](https://github.com/makewhatis/rhapsody/issues/364)) ([493e636](https://github.com/makewhatis/rhapsody/commit/493e636dcef9f51da349db3d4210912ec9136a3e))
* **orchestrator:** log why a parked approved PR never reaches auto-merge (STUDIO-1441) ([#367](https://github.com/makewhatis/rhapsody/issues/367)) ([90ce9eb](https://github.com/makewhatis/rhapsody/commit/90ce9ebafc1fdc8e2e43545d8e4ee1bc7af3bb7e))
* **orchestrator:** mark an escalation superseded when its head moves (STUDIO-1005) ([#217](https://github.com/makewhatis/rhapsody/issues/217)) ([4fa54b2](https://github.com/makewhatis/rhapsody/commit/4fa54b2c9a150336cbe96dd46ef83e82300e060f))
* **orchestrator:** never replay a landed lead action, and wait a full tick for admission (STUDIO-1436) ([#363](https://github.com/makewhatis/rhapsody/issues/363)) ([cfafd3f](https://github.com/makewhatis/rhapsody/commit/cfafd3f2c0ee5b6dcafa22ddb99f2c132f32f560))
* **orchestrator:** only probe Claude usage when a Claude harness is configured (STUDIO-1469) ([#374](https://github.com/makewhatis/rhapsody/issues/374)) ([2fb465b](https://github.com/makewhatis/rhapsody/commit/2fb465bc4ddf780e99f22392ef2d8565cc812a24))
* **orchestrator:** park blocked work and stop same-head churn (STUDIO-1156) ([#317](https://github.com/makewhatis/rhapsody/issues/317)) ([0ba9878](https://github.com/makewhatis/rhapsody/commit/0ba9878da8df4aa2f82b937489b120e92cb8d965))
* **orchestrator:** prevent stale event wedge kills (STUDIO-1262) ([#343](https://github.com/makewhatis/rhapsody/issues/343)) ([d71ee22](https://github.com/makewhatis/rhapsody/commit/d71ee226191da0eaca26cf89f2d0ca12d0e55787))
* **orchestrator:** queue non-steerable operator messages (STUDIO-1209) ([#329](https://github.com/makewhatis/rhapsody/issues/329)) ([fa857b2](https://github.com/makewhatis/rhapsody/commit/fa857b25f2cf3d68cc3badec32aef486b969b53b))
* **orchestrator:** re-arm stopped review rounds locally (STUDIO-1182) ([#324](https://github.com/makewhatis/rhapsody/issues/324)) ([eee1370](https://github.com/makewhatis/rhapsody/commit/eee1370dd7866e46f540fbed7e037065cfea703f))
* **orchestrator:** reap idle ticking agents after the stall window (STUDIO-1177) ([#323](https://github.com/makewhatis/rhapsody/issues/323)) ([dba7b40](https://github.com/makewhatis/rhapsody/commit/dba7b40ba224f0943b4ecb24ad6d54306ce5be49))
* **orchestrator:** reconcile open reviews against the live config (STUDIO-1022) ([#228](https://github.com/makewhatis/rhapsody/issues/228)) ([4b2d64f](https://github.com/makewhatis/rhapsody/commit/4b2d64f590a3fb5163a3e414febc86f7deef3008))
* **orchestrator:** record and report an unapplied advise-mode decision (STUDIO-1330) ([#354](https://github.com/makewhatis/rhapsody/issues/354)) ([9c28943](https://github.com/makewhatis/rhapsody/commit/9c2894318e7beddc57bedec9a40741abb8400201))
* **orchestrator:** refuse auto-merge for a held ticket at every adjudication arm (STUDIO-964) ([#285](https://github.com/makewhatis/rhapsody/issues/285)) ([cffa135](https://github.com/makewhatis/rhapsody/commit/cffa1355b8a37e32e26a641a7214db7b9cf96f15))
* **orchestrator:** resolve room-post targets from refs as well as the body (STUDIO-1052) ([#286](https://github.com/makewhatis/rhapsody/issues/286)) ([5cb3ca4](https://github.com/makewhatis/rhapsody/commit/5cb3ca4a4f53bf56247347668724a9d51c940845))
* **orchestrator:** resume drain-parked conversations across restarts (STUDIO-1259) ([#342](https://github.com/makewhatis/rhapsody/issues/342)) ([c7c8ea9](https://github.com/makewhatis/rhapsody/commit/c7c8ea9dfe65fcb6a6ffa2647937b365bf9dff66))
* **orchestrator:** resume rejected-login claims without the label (STUDIO-1200) ([#325](https://github.com/makewhatis/rhapsody/issues/325)) ([1bc85d6](https://github.com/makewhatis/rhapsody/commit/1bc85d626c4e488c6238dcd9eb5a741f08a1eaa6))
* **orchestrator:** retry held credentials with ticket canaries (STUDIO-1211) ([#330](https://github.com/makewhatis/rhapsody/issues/330)) ([2a819c7](https://github.com/makewhatis/rhapsody/commit/2a819c792171d157fa7063f2ce40111a8ea9f8f1))
* **orchestrator:** review solo pull requests (STUDIO-1173) ([#319](https://github.com/makewhatis/rhapsody/issues/319)) ([befa1ab](https://github.com/makewhatis/rhapsody/commit/befa1abe587b76de865b107a8b771ee4b122d0be))
* **orchestrator:** scope credential preflight and allow unknown logins (STUDIO-1144) ([#310](https://github.com/makewhatis/rhapsody/issues/310)) ([a3a4730](https://github.com/makewhatis/rhapsody/commit/a3a47307347b8bd9df9f1f8cff7123e40b860599))
* **orchestrator:** send the manager decision contract on the live prompt (STUDIO-1054) ([#287](https://github.com/makewhatis/rhapsody/issues/287)) ([e51aea3](https://github.com/makewhatis/rhapsody/commit/e51aea32b08f4444941f6b958ad2db14fcef2cec))
* **orchestrator:** settle a cancelled brokered run's usage from the broker receipt (STUDIO-1047) ([#268](https://github.com/makewhatis/rhapsody/issues/268)) ([018b8a0](https://github.com/makewhatis/rhapsody/commit/018b8a0f1f19c12397d47977736742f52f73093a))
* **orchestrator:** skip fresh teammate memory prefetch recalls (STUDIO-1270) ([#348](https://github.com/makewhatis/rhapsody/issues/348)) ([fb01cf8](https://github.com/makewhatis/rhapsody/commit/fb01cf80b362159f8c581455a2fef40aec521691))
* **orchestrator:** stop a late handoff un-terminating a merged ticket, and retry auto-done (STUDIO-1007) ([#225](https://github.com/makewhatis/rhapsody/issues/225)) ([c306001](https://github.com/makewhatis/rhapsody/commit/c30600119573763d2704754156be065446fd35cb))
* **orchestrator:** stop a released human hold reopening the author on a spent summons (STUDIO-1443) ([#369](https://github.com/makewhatis/rhapsody/issues/369)) ([0b9fdc5](https://github.com/makewhatis/rhapsody/commit/0b9fdc543b37e54d8e56067bd677885544d7eac5))
* **orchestrator:** stop a self-authored summons re-dispatching the author (STUDIO-1045) ([#265](https://github.com/makewhatis/rhapsody/issues/265)) ([5520c97](https://github.com/makewhatis/rhapsody/commit/5520c9770c645d36985e94f66134f133060567f3))
* **orchestrator:** stop paging a human for a head no reviewer has read (STUDIO-1021) ([#227](https://github.com/makewhatis/rhapsody/issues/227)) ([222d79b](https://github.com/makewhatis/rhapsody/commit/222d79b99f381fc2c014a008b67e9e2c8a63e2f5))
* **orchestrator:** stop persisting empty keepalive agent events (STUDIO-1375) ([#358](https://github.com/makewhatis/rhapsody/issues/358)) ([c68f6da](https://github.com/makewhatis/rhapsody/commit/c68f6da35fcf15f309c7e0ff8bff0e93b4c5930e))
* **orchestrator:** stop startup cleanup blocking the first snapshot (STUDIO-1465) ([#370](https://github.com/makewhatis/rhapsody/issues/370)) ([38892d2](https://github.com/makewhatis/rhapsody/commit/38892d2e39d65434d2759a73e4afb884eb2d5637))
* **orchestrator:** wake healthy account continuations early (STUDIO-1217) ([#331](https://github.com/makewhatis/rhapsody/issues/331)) ([aa842e3](https://github.com/makewhatis/rhapsody/commit/aa842e31675eb9bd9dc85531d354e746804e1ea4))
* **provider-broker:** bound usage parsing, gate the loopback stack, correct review docs (STUDIO-1024) ([#229](https://github.com/makewhatis/rhapsody/issues/229)) ([b3b1b9e](https://github.com/makewhatis/rhapsody/commit/b3b1b9e9f64feef83a35fda0035a977f4a5d5320))
* **release:** serialize the keychain search list with the shared lock (STUDIO-1280) ([#350](https://github.com/makewhatis/rhapsody/issues/350)) ([f22a7de](https://github.com/makewhatis/rhapsody/commit/f22a7de6a388c49520420ee8c10b2c8f64f5f2d5))
* **rhapsodyd:** isolate the daemon test runtime home and self-heal runtime.json (STUDIO-1041) ([#260](https://github.com/makewhatis/rhapsody/issues/260)) ([c748776](https://github.com/makewhatis/rhapsody/commit/c7487765d0276e453fe8bef323fbda3c46c32463))
* **rhapsodyd:** read a rejected owner on Linux and move PR-time test there (STUDIO-1029) ([#236](https://github.com/makewhatis/rhapsody/issues/236)) ([c3d42b8](https://github.com/makewhatis/rhapsody/commit/c3d42b8792d041d9faa19d93b9d0fdf725826c1c))
* **telemetry:** verify an https OTLP endpoint against the platform trust store (STUDIO-1397) ([#361](https://github.com/makewhatis/rhapsody/issues/361)) ([aee3778](https://github.com/makewhatis/rhapsody/commit/aee37780ed5063e7a63ea97bde753d2e4a686494))
* **tracker:** stop local run keys burning Linear quota (STUDIO-1172) ([#320](https://github.com/makewhatis/rhapsody/issues/320)) ([06e5c70](https://github.com/makewhatis/rhapsody/commit/06e5c708c86d6f395b42c1265322fe1fcfd4edf6))
* **web:** label the attempt picker against the ticket's real total (STUDIO-1376) ([#359](https://github.com/makewhatis/rhapsody/issues/359)) ([a6b83da](https://github.com/makewhatis/rhapsody/commit/a6b83da43a120f892c6ce96afd26df6a7df138b6))
* **web:** rebuild the run-detail header as three rows (STUDIO-1023) ([#283](https://github.com/makewhatis/rhapsody/issues/283)) ([2ceae71](https://github.com/makewhatis/rhapsody/commit/2ceae7113059a61b3314c50a8addfb3476ffdc63))
* **web:** stop a blank tracker state guessing a Queued board lane (STUDIO-1039) ([#266](https://github.com/makewhatis/rhapsody/issues/266)) ([0a55664](https://github.com/makewhatis/rhapsody/commit/0a55664265a6e801de06704930840b8409710021))


### Performance Improvements

* **orchestrator:** walk worktrees for startup terminal cleanup (STUDIO-1466) ([#371](https://github.com/makewhatis/rhapsody/issues/371)) ([0286e9c](https://github.com/makewhatis/rhapsody/commit/0286e9c09601ee2835e5ca27695fc3e8d6156a4e))

## [0.3.6](https://github.com/makewhatis/rhapsody/compare/v0.3.5...v0.3.6) (2026-09-21)


### Features

* **config,orchestrator:** meter spend by provider and stop at a daily budget (STUDIO-957) ([#199](https://github.com/makewhatis/rhapsody/issues/199)) ([3a5bcad](https://github.com/makewhatis/rhapsody/commit/3a5bcad73caffb6ff7c0c205ee45c6f9637bbfe7))
* **config,orchestrator:** pin required reviewers on every pull request (STUDIO-951) ([#190](https://github.com/makewhatis/rhapsody/issues/190)) ([763838e](https://github.com/makewhatis/rhapsody/commit/763838ebcafc6f9da01f3325e0c393ebb4876b8c))
* **config,orchestrator:** scope review.auto_merge per project (STUDIO-927) ([#179](https://github.com/makewhatis/rhapsody/issues/179)) ([81f4732](https://github.com/makewhatis/rhapsody/commit/81f4732ea89ef67b507865b4fd8233d2f7c2f234))
* **orchestrator:** carry a review verdict across an unchanged head move (STUDIO-960) ([#194](https://github.com/makewhatis/rhapsody/issues/194)) ([0b6cf09](https://github.com/makewhatis/rhapsody/commit/0b6cf09f763971fd98644364bd926728deea2eff))
* **orchestrator:** gate auto-promote to named backlog states (STUDIO-948) ([#185](https://github.com/makewhatis/rhapsody/issues/185)) ([aa6eb60](https://github.com/makewhatis/rhapsody/commit/aa6eb60e1fa6581a5e6f6611a897cd440698c5ae))
* **orchestrator:** give reviews their own global concurrency budget (STUDIO-950) ([#187](https://github.com/makewhatis/rhapsody/issues/187)) ([f00b6ce](https://github.com/makewhatis/rhapsody/commit/f00b6ce70b24959532980e04069e2a2961856c42))
* **orchestrator:** make PR-state polling free with conditional requests (STUDIO-974) ([#204](https://github.com/makewhatis/rhapsody/issues/204)) ([a1e0a00](https://github.com/makewhatis/rhapsody/commit/a1e0a00b3b0c5ce2b08a83200fecf4273075c949))
* **orchestrator:** make review rounds 2+ read the delta and their prior findings (STUDIO-959) ([#193](https://github.com/makewhatis/rhapsody/issues/193)) ([0cbe20e](https://github.com/makewhatis/rhapsody/commit/0cbe20e3fa4395bf2a329748fe5a9ecf14bb3dcd))
* **orchestrator:** poke the author of a finished run's still-draft pull request (STUDIO-962) ([#195](https://github.com/makewhatis/rhapsody/issues/195)) ([a476c2d](https://github.com/makewhatis/rhapsody/commit/a476c2d51b2f93a9682749f58885e182512f2b33))
* **orchestrator:** refuse rhapsody:human tickets at dispatch (STUDIO-949) ([#186](https://github.com/makewhatis/rhapsody/issues/186)) ([d3a8251](https://github.com/makewhatis/rhapsody/commit/d3a8251f2c35a8f9aa8d664aa98e0bf0e0477e3d))
* **orchestrator:** stop a run at its per-run token ceiling (STUDIO-967) ([#208](https://github.com/makewhatis/rhapsody/issues/208)) ([3a8ab00](https://github.com/makewhatis/rhapsody/commit/3a8ab0002d5038477c9e3cd7e730e525559a872b))
* **web:** add a board view where a card is a ticket (STUDIO-925) ([#178](https://github.com/makewhatis/rhapsody/issues/178)) ([2fc26f7](https://github.com/makewhatis/rhapsody/commit/2fc26f7de003ec8f286056f3afa90fb3319e4797))
* **web:** fix the board's lane axis, pin four fixed-width lanes, add a lane-width control (STUDIO-930) ([#180](https://github.com/makewhatis/rhapsody/issues/180)) ([19ed6e8](https://github.com/makewhatis/rhapsody/commit/19ed6e89e47cec99cbc47e7245c8cd9565b1464f))
* **web:** move display options into a header popover and drop the status filter on the board (STUDIO-932) ([#181](https://github.com/makewhatis/rhapsody/issues/181)) ([080b610](https://github.com/makewhatis/rhapsody/commit/080b610dbad1f44a6b066777b63befd6d7bc8207))
* **web:** show a ticket's reviews in the run detail strip (STUDIO-976) ([#209](https://github.com/makewhatis/rhapsody/issues/209)) ([cdb90d1](https://github.com/makewhatis/rhapsody/commit/cdb90d1caceb03b45b66ef21e221e4bb4e239da1))
* **web:** show a ticket's token cost by provider and live-run activity (STUDIO-926) ([#177](https://github.com/makewhatis/rhapsody/issues/177)) ([71087e9](https://github.com/makewhatis/rhapsody/commit/71087e95bef614a95a7a6a6c9d03ad7c942e5053))
* **web:** show a ticket's whole-store token total on its run detail (STUDIO-975) ([#206](https://github.com/makewhatis/rhapsody/issues/206)) ([c89c2e9](https://github.com/makewhatis/rhapsody/commit/c89c2e9db18f56932e46037d731ac4b40f3d4368))
* **web:** surface a budget-held ticket on the console (STUDIO-970) ([#205](https://github.com/makewhatis/rhapsody/issues/205)) ([4b20307](https://github.com/makewhatis/rhapsody/commit/4b20307c258449f829d19e69a271d6e702975465))


### Bug Fixes

* **desktop:** poll notarytool instead of --wait so a crash stops discarding an accepted submission (STUDIO-877) ([#184](https://github.com/makewhatis/rhapsody/issues/184)) ([b46b048](https://github.com/makewhatis/rhapsody/commit/b46b048df894e3868a368f6c2bb05fc78edb164d))
* **httpapi:** fold review runs into their ticket in the board counts (STUDIO-965) ([#202](https://github.com/makewhatis/rhapsody/issues/202)) ([e376c2e](https://github.com/makewhatis/rhapsody/commit/e376c2ec3b684ed78be2a7debd0fe6f85c7252aa))
* **orchestrator:** let the manager decide ship-or-escalate at the review round threshold (STUDIO-956) ([#192](https://github.com/makewhatis/rhapsody/issues/192)) ([a552f68](https://github.com/makewhatis/rhapsody/commit/a552f68a3efdac4ebc6ec683d7d84cc8fec88dcd))
* **orchestrator:** name auto-merge's decline reason in the reconciliation sweep ([#175](https://github.com/makewhatis/rhapsody/issues/175)) ([9c530d2](https://github.com/makewhatis/rhapsody/commit/9c530d286105331af2ac5595406845a4aa0d08f7))
* **orchestrator:** re-read a watched head before dispatching its review (STUDIO-953) ([#189](https://github.com/makewhatis/rhapsody/issues/189)) ([59f311f](https://github.com/makewhatis/rhapsody/commit/59f311ff4d1e8abe398b3efb4fb20fced292ce61))
* **orchestrator:** resume the review loop when a shipped pull request gets another commit (STUDIO-971) ([#203](https://github.com/makewhatis/rhapsody/issues/203)) ([58b754c](https://github.com/makewhatis/rhapsody/commit/58b754c3e907f7a7cca60fa761aa7503f8af6b67))
* **orchestrator:** route a conflicted pull request back to its author (STUDIO-961) ([#196](https://github.com/makewhatis/rhapsody/issues/196)) ([e2c3be3](https://github.com/makewhatis/rhapsody/commit/e2c3be39fd36cd08581022523fede8ebedf020ed))
* **store,httpapi,web:** filter the board's active feed to each issue's latest run outcome (STUDIO-931) ([#182](https://github.com/makewhatis/rhapsody/issues/182)) ([8598156](https://github.com/makewhatis/rhapsody/commit/85981564d98bf439d7022de9408a15a43d82d869))
* **web:** open a reviewer chip's own run and count runs in the Running lane (STUDIO-955) ([#191](https://github.com/makewhatis/rhapsody/issues/191)) ([0222cdc](https://github.com/makewhatis/rhapsody/commit/0222cdcd2ee3d8032e39beab2c69db6ab84e3a09))
* **web:** read a parked ticket as parked, not queued (STUDIO-966) ([#201](https://github.com/makewhatis/rhapsody/issues/201)) ([1883c1d](https://github.com/makewhatis/rhapsody/commit/1883c1dbc34b520351d11fab566ea9ce4e334f69))
* **web:** say alice is reviewing STUDIO-957 in the review row, not just to a screen reader (STUDIO-968) ([#200](https://github.com/makewhatis/rhapsody/issues/200)) ([6e2741e](https://github.com/makewhatis/rhapsody/commit/6e2741ef4e92b800bef99c529aed778b4d0d354d))
* **web:** show each review's own provider on the board card (STUDIO-952) ([#188](https://github.com/makewhatis/rhapsody/issues/188)) ([debe199](https://github.com/makewhatis/rhapsody/commit/debe19920b5035469be595c0c5dbbfae4809abc4))

## [0.3.5](https://github.com/makewhatis/rhapsody/compare/v0.3.4...v0.3.5) (2026-09-16)


### Features

* **agent,config,orchestrator:** add an opencode backend behind the existing Runner/Session traits (STUDIO-902) ([#169](https://github.com/makewhatis/rhapsody/issues/169)) ([69e1435](https://github.com/makewhatis/rhapsody/commit/69e1435b056e999a5ef46d2a0326ce7eca1a8339))
* **agent:** introduce the pluggable-harnesses contract, Claude re-expressed behind it (STUDIO-900) ([#167](https://github.com/makewhatis/rhapsody/issues/167)) ([57acf81](https://github.com/makewhatis/rhapsody/commit/57acf8102dc74a614b37dcda51883f485f4773bd))
* **config,orchestrator:** let a review run use its own model (STUDIO-901) ([#168](https://github.com/makewhatis/rhapsody/issues/168)) ([e709797](https://github.com/makewhatis/rhapsody/commit/e7097974262a7c981c555b6db68f4badca1ad1fd))
* **config:** add one harness-name registry consulted by both validation sites ([#164](https://github.com/makewhatis/rhapsody/issues/164)) ([3953125](https://github.com/makewhatis/rhapsody/commit/3953125a83e729e285c9db8e065aeb44574e3d10))
* **httpapi,web:** a review row says which ticket it is reviewing (STUDIO-834) ([#150](https://github.com/makewhatis/rhapsody/issues/150)) ([6c93d59](https://github.com/makewhatis/rhapsody/commit/6c93d595a09f5e9af8306e7af2039bb9c7941905))
* **orchestrator,agent:** make a teammate's profile model and effort live (STUDIO-868) ([#152](https://github.com/makewhatis/rhapsody/issues/152)) ([8e1db25](https://github.com/makewhatis/rhapsody/commit/8e1db2564745bf36c06558d18a8237c9b13fef95))
* **orchestrator,desktop:** drain and restart so in-flight runs finish before an upgrade (STUDIO-880) ([#159](https://github.com/makewhatis/rhapsody/issues/159)) ([afa3ca4](https://github.com/makewhatis/rhapsody/commit/afa3ca4c3be97ccc118efbcbd89ded71249467ed))
* **orchestrator,web:** report a ticket whose board state and activity disagree (STUDIO-898) ([#166](https://github.com/makewhatis/rhapsody/issues/166)) ([6b71ec2](https://github.com/makewhatis/rhapsody/commit/6b71ec2d51c62b72d657f71b5b0dfc130374ef00))
* **orchestrator:** adopt a review-state pull request nothing is watching (STUDIO-838) ([#145](https://github.com/makewhatis/rhapsody/issues/145)) ([10d0147](https://github.com/makewhatis/rhapsody/commit/10d01472526c7177fb998b0623c48470ddca4483))
* **orchestrator:** merge a pull request whose reviews and CI have cleared (STUDIO-874) ([#156](https://github.com/makewhatis/rhapsody/issues/156)) ([1477359](https://github.com/makewhatis/rhapsody/commit/1477359cdb2b5ac201c6feb29b83da8294f26de7))
* **rhapsodyd:** report a teammate's resolved harness in teams show (STUDIO-903) ([#170](https://github.com/makewhatis/rhapsody/issues/170)) ([784a160](https://github.com/makewhatis/rhapsody/commit/784a16081a4a098d5328a8326e91303c7366d3c1))
* **store:** record and surface what actually ran a run (STUDIO-909) ([#173](https://github.com/makewhatis/rhapsody/issues/173)) ([3309501](https://github.com/makewhatis/rhapsody/commit/3309501878517628b5520059b7999837627ed995))


### Bug Fixes

* **agent:** kill the agent's whole process tree, not just its group (STUDIO-871) ([#155](https://github.com/makewhatis/rhapsody/issues/155)) ([c261902](https://github.com/makewhatis/rhapsody/commit/c2619020f88eba9970d33ced564468be0eed6666))
* **config,orchestrator:** reject and report a reviewer count the roster cannot satisfy (STUDIO-891) ([#163](https://github.com/makewhatis/rhapsody/issues/163)) ([c9630b2](https://github.com/makewhatis/rhapsody/commit/c9630b26f96904616cbc6c8fc66dbaf8587abb6c))
* **orchestrator,tracker:** link a pull request to its ticket so review findings re-engage the author (STUDIO-875) ([#157](https://github.com/makewhatis/rhapsody/issues/157)) ([977c882](https://github.com/makewhatis/rhapsody/commit/977c882f84349cbd440c47b162396b9603e79524))
* **orchestrator:** distinguish an undeclared review verdict from changes requested (STUDIO-894) ([#165](https://github.com/makewhatis/rhapsody/issues/165)) ([cb5cf3a](https://github.com/makewhatis/rhapsody/commit/cb5cf3a13bedff56833113b9c3f2c4d80646b543))
* **orchestrator:** move a ticket out of review when its review files findings (STUDIO-839) ([#147](https://github.com/makewhatis/rhapsody/issues/147)) ([6270375](https://github.com/makewhatis/rhapsody/commit/6270375be2621ca15c16ecd2e4a412ba3e72f6d7))
* **orchestrator:** refuse a draft pull request instead of retrying its merge forever (STUDIO-881) ([#161](https://github.com/makewhatis/rhapsody/issues/161)) ([ded2de4](https://github.com/makewhatis/rhapsody/commit/ded2de4c278ed4cb47a6d905338362e593c932c3))
* **orchestrator:** remember a summons so a capacity-held ticket is not stranded (STUDIO-885) ([#162](https://github.com/makewhatis/rhapsody/issues/162)) ([c13d056](https://github.com/makewhatis/rhapsody/commit/c13d05673b04f9fa79ca43f3702e215d64c47471))
* **orchestrator:** route a summons through the daemon's own pull-request link (STUDIO-882) ([#160](https://github.com/makewhatis/rhapsody/issues/160)) ([5a3d54c](https://github.com/makewhatis/rhapsody/commit/5a3d54c708c9fef92c22c9881510ea6042ab93ba))
* **orchestrator:** scope review.model to the reviewer's harness (STUDIO-908) ([#172](https://github.com/makewhatis/rhapsody/issues/172)) ([1982d4e](https://github.com/makewhatis/rhapsody/commit/1982d4e2de47d7221d802014b1211db28b32f39c))
* **orchestrator:** treat a duplicate pull-request link as success (STUDIO-904) ([#171](https://github.com/makewhatis/rhapsody/issues/171)) ([2baee96](https://github.com/makewhatis/rhapsody/commit/2baee96da32ef221c76637236da9677ea540afac))

## [0.3.4](https://github.com/makewhatis/rhapsody/compare/v0.3.3...v0.3.4) (2026-09-10)


### Features

* **ci:** add a rhapsody@rc Homebrew cask tracking prerelease tags (STUDIO-648) ([#52](https://github.com/makewhatis/rhapsody/issues/52)) ([5f1400b](https://github.com/makewhatis/rhapsody/commit/5f1400b6c25527c6ba80dd7d66e755bc0bf1636f))
* **config,httpapi,mcp,web:** expose reinstate and list-invalidated for the Memory page (STUDIO-689) ([#77](https://github.com/makewhatis/rhapsody/issues/77)) ([d58a20f](https://github.com/makewhatis/rhapsody/commit/d58a20f83219783ce154fa99c9467ace982f515a))
* **config,orchestrator:** give the triage turn a budget it can finish inside (STUDIO-673) ([#66](https://github.com/makewhatis/rhapsody/issues/66)) ([5968561](https://github.com/makewhatis/rhapsody/commit/5968561477c349faa000ea8ed9f98ef7693e19c5))
* **config,orchestrator:** put Teams memory on the hindsight cloud bank, prefetched off the dispatch path (STUDIO-660) ([#58](https://github.com/makewhatis/rhapsody/issues/58)) ([3bf914a](https://github.com/makewhatis/rhapsody/commit/3bf914add86567f44f763c8f71a3b25a2be1f6dd))
* **config:** add a teams.review.mode enum and cut the quorum over (STUDIO-719) ([#91](https://github.com/makewhatis/rhapsody/issues/91)) ([0d7f62f](https://github.com/makewhatis/rhapsody/commit/0d7f62fedabc83b7f7880aed883315f1a767db97))
* **config:** add capabilities registry module (BO-11) ([991f964](https://github.com/makewhatis/rhapsody/commit/991f964678d8ae82cb8a8da926c7b97b6e8c6794))
* **config:** add capabilities registry module (BO-11) ([cbfb707](https://github.com/makewhatis/rhapsody/commit/cbfb707be65ff82ab361293af8dfe18735ccba0e))
* **config:** add the inert Teams toggle, roster and teams.yaml loader (STUDIO-639) ([#47](https://github.com/makewhatis/rhapsody/issues/47)) ([f012bd3](https://github.com/makewhatis/rhapsody/commit/f012bd38a1c8da2e128ecc2c61a33bc3158d9054))
* **config:** default GitHub PR label to "rhapsody" ([#36](https://github.com/makewhatis/rhapsody/issues/36)) ([b06d6d3](https://github.com/makewhatis/rhapsody/commit/b06d6d3f985bb0df033348af256aee59c39bab74))
* **config:** evolvable capabilities registry, atomic writes (review feedback) ([465e57e](https://github.com/makewhatis/rhapsody/commit/465e57e06f67ed9780b773ee1b8350f711c33c4e))
* **config:** resolve Teams profiles from versioned built-ins, with teams show/fork (STUDIO-642) ([#48](https://github.com/makewhatis/rhapsody/issues/48)) ([c379a0d](https://github.com/makewhatis/rhapsody/commit/c379a0dead8d365dfcd6cad972be412a957f1e0c))
* **httpapi,web:** open the team room to the operator (STUDIO-661) ([#59](https://github.com/makewhatis/rhapsody/issues/59)) ([bbffe58](https://github.com/makewhatis/rhapsody/commit/bbffe585a7490611506ffe9d0d42e1fcf8e31d38))
* **httpapi,web:** show a ticket's real state in the Jobs worklist (STUDIO-702) ([#84](https://github.com/makewhatis/rhapsody/issues/84)) ([cfede6d](https://github.com/makewhatis/rhapsody/commit/cfede6d112a501dab2a57084cb296d25ac526c7a))
* **httpapi,web:** steer the review watch set from the authenticated console (STUDIO-722) ([#95](https://github.com/makewhatis/rhapsody/issues/95)) ([b0650f9](https://github.com/makewhatis/rhapsody/commit/b0650f95f759ab5d7c791c556b24b6b79c60e451))
* **httpapi:** capabilities in config CRUD + registry endpoint (BO-13) ([0fb78ba](https://github.com/makewhatis/rhapsody/commit/0fb78baf7abd18d5081b7fec9bc482ed7f1733d4))
* **httpapi:** capabilities in config CRUD + registry endpoint (BO-13) ([be515fe](https://github.com/makewhatis/rhapsody/commit/be515fe152be57e1a17b17c2738bf00efdc09de3))
* **mcp,core:** alias the symphony contracts and ship the rhapsody names (STUDIO-603) ([#44](https://github.com/makewhatis/rhapsody/issues/44)) ([47664d4](https://github.com/makewhatis/rhapsody/commit/47664d42504d0d0359dbc1b20e6d95b07384287f))
* **orchestrator,config:** let the manager act on operator room posts (STUDIO-678) ([#70](https://github.com/makewhatis/rhapsody/issues/70)) ([cd6cc73](https://github.com/makewhatis/rhapsody/commit/cd6cc73ce8d1a2195635afd5b1f047c48b657a68))
* **orchestrator,mcp:** let a teammate post to the team room, host-stamped (STUDIO-653) ([#56](https://github.com/makewhatis/rhapsody/issues/56)) ([c8320f3](https://github.com/makewhatis/rhapsody/commit/c8320f362228bbcdcaed75e21925d954bd674016))
* **orchestrator,tracker:** fan a teammate's handoff out to a review quorum (STUDIO-659) ([#57](https://github.com/makewhatis/rhapsody/issues/57)) ([e03d6c6](https://github.com/makewhatis/rhapsody/commit/e03d6c6f35fa5e671f08aef0255c9a6568e7dcd9))
* **orchestrator,web:** retain the teammate on a job that has left running (STUDIO-735) ([#97](https://github.com/makewhatis/rhapsody/issues/97)) ([f684b73](https://github.com/makewhatis/rhapsody/commit/f684b734cdf4ec53c675925360a19f3cfcda089f))
* **orchestrator,workspace:** dispatch a review run onto a detached PR-head worktree (STUDIO-715) ([#89](https://github.com/makewhatis/rhapsody/issues/89)) ([e83feb6](https://github.com/makewhatis/rhapsody/commit/e83feb611901aa570ea2555d95344be8d7a9b2e7))
* **orchestrator:** add a number-keyed gh PR-state primitive (STUDIO-710) ([#87](https://github.com/makewhatis/rhapsody/issues/87)) ([45ab0d0](https://github.com/makewhatis/rhapsody/commit/45ab0d099643011f7465b199a365342687d181e4))
* **orchestrator:** add a team-scoped manager knowledge read accessor (STUDIO-729) ([#98](https://github.com/makewhatis/rhapsody/issues/98)) ([a2b7420](https://github.com/makewhatis/rhapsody/commit/a2b74209cccb8660f339dbb43fb527441bd17969))
* **orchestrator:** add an implementation-only capacity count (STUDIO-799) ([#126](https://github.com/makewhatis/rhapsody/issues/126)) ([cb2dfd1](https://github.com/makewhatis/rhapsody/commit/cb2dfd1b7b968fc9689f04f40fd217fc135a5860))
* **orchestrator:** answer a terminal ticket's and a PR's outcome (STUDIO-730) ([#99](https://github.com/makewhatis/rhapsody/issues/99)) ([a7e0c46](https://github.com/makewhatis/rhapsody/commit/a7e0c4654fe1e442d9971dbf8b7f649ed7d12281))
* **orchestrator:** answer an operator's question from the team's own records (STUDIO-731) ([#101](https://github.com/makewhatis/rhapsody/issues/101)) ([861320a](https://github.com/makewhatis/rhapsody/commit/861320a13f1cde81e590b869bf4e37ed3fd51711))
* **orchestrator:** bound the manager's answer so its records survive (STUDIO-732) ([#105](https://github.com/makewhatis/rhapsody/issues/105)) ([9fb486d](https://github.com/makewhatis/rhapsody/commit/9fb486dc2b4cee700d96e0217f4c0fd09845226c))
* **orchestrator:** count retry-parked runs against a teammate's capacity (STUDIO-801) ([#128](https://github.com/makewhatis/rhapsody/issues/128)) ([1c7b654](https://github.com/makewhatis/rhapsody/commit/1c7b654595732d4e6e360575d2127deac42433ee))
* **orchestrator:** dispatch credential-liveness preflight (BO-59) ([1dcb4ff](https://github.com/makewhatis/rhapsody/commit/1dcb4ff86e4ecb538cf4b4fb5b4aedccbd278cf9))
* **orchestrator:** dispatch preflight — probe agent-credential liveness (BO-59) ([6063349](https://github.com/makewhatis/rhapsody/commit/60633491491267155d700761b45bf3c5b0cb6394))
* **orchestrator:** fire a re-review from an edge-triggered PR watcher (STUDIO-721) ([#93](https://github.com/makewhatis/rhapsody/issues/93)) ([0833cd8](https://github.com/makewhatis/rhapsody/commit/0833cd8ecf4204f8b2cbef6d5d21a864b328b875))
* **orchestrator:** give a teammate the team room to wake up to (STUDIO-650) ([#54](https://github.com/makewhatis/rhapsody/issues/54)) ([2389bb8](https://github.com/makewhatis/rhapsody/commit/2389bb8b693dca9f2f7fd015399bf52acbe9a68e))
* **orchestrator:** give each teammate a local, inspectable memory (STUDIO-645) ([#51](https://github.com/makewhatis/rhapsody/issues/51)) ([9452a34](https://github.com/makewhatis/rhapsody/commit/9452a34d77ac38199bf0c6f27fa33e607562b761))
* **orchestrator:** guarantee the summon token on a review completion (STUDIO-723) ([#94](https://github.com/makewhatis/rhapsody/issues/94)) ([4ef3b60](https://github.com/makewhatis/rhapsody/commit/4ef3b603831ce5767be4c4bef49523d46249ab91))
* **orchestrator:** hold dispatch until the team has taken the ticket (STUDIO-669) ([#62](https://github.com/makewhatis/rhapsody/issues/62)) ([b1bf433](https://github.com/makewhatis/rhapsody/commit/b1bf433d861e3ea18823634b765b1576b26058ee))
* **orchestrator:** hold over-cap work in the single-project select ladder (STUDIO-802) ([#129](https://github.com/makewhatis/rhapsody/issues/129)) ([d7d5260](https://github.com/makewhatis/rhapsody/commit/d7d52603d3c6272fc8237ee816d5b0bac9d203b6))
* **orchestrator:** introduce a reviewed PR only from a trusted origin (STUDIO-720) ([#92](https://github.com/makewhatis/rhapsody/issues/92)) ([e2a25a7](https://github.com/makewhatis/rhapsody/commit/e2a25a7e1d904e3a299e8216d176982ee88fdfad))
* **orchestrator:** merge a run's pull request from the console (STUDIO-767) ([#116](https://github.com/makewhatis/rhapsody/issues/116)) ([10aee2e](https://github.com/makewhatis/rhapsody/commit/10aee2e2c979872765e7f0c47a29538393b2ef42))
* **orchestrator:** mirror the capacity hold into the multi-project select ladder (STUDIO-803) ([#132](https://github.com/makewhatis/rhapsody/issues/132)) ([0bb0dfe](https://github.com/makewhatis/rhapsody/commit/0bb0dfeba79917e0ff08501e2009114be12cf860))
* **orchestrator:** move a ticket to Done when its pull request merges (STUDIO-712) ([#136](https://github.com/makewhatis/rhapsody/issues/136)) ([ba2dc70](https://github.com/makewhatis/rhapsody/commit/ba2dc708f85832780be3cf2ef0c3ea7b3f6ec49a))
* **orchestrator:** re-arm the tick when a worker exit frees held capacity (STUDIO-804) ([#130](https://github.com/makewhatis/rhapsody/issues/130)) ([3951a81](https://github.com/makewhatis/rhapsody/commit/3951a8121a61dd779999190e3d3fd4f1b3d4db1e))
* **orchestrator:** resolve, prepend, and thread capabilities into turn-1 prompt (BO-12) ([31fcefe](https://github.com/makewhatis/rhapsody/commit/31fcefeb2fefc57e5a5d24320c95d54cdc39ed3c))
* **orchestrator:** resolve, prepend, and thread capabilities into turn-1 prompt (BO-12) ([7c4dff8](https://github.com/makewhatis/rhapsody/commit/7c4dff8a98b715576f5d6032eda8ec0a9ab3f846))
* **orchestrator:** route dispatch to a Teams identity, sync and deterministic (STUDIO-643) ([#49](https://github.com/makewhatis/rhapsody/issues/49)) ([ba57a47](https://github.com/makewhatis/rhapsody/commit/ba57a4705a164aed58ca02254549de862ac7ff94))
* **orchestrator:** triage tickets to a Teams identity off the control loop (STUDIO-644) ([#50](https://github.com/makewhatis/rhapsody/issues/50)) ([6b19bd1](https://github.com/makewhatis/rhapsody/commit/6b19bd164ceb34fc14b3c6d61e4cd761afe0ad4b))
* **orchestrator:** wind a ticketless review run down without a Linear state (STUDIO-716) ([#90](https://github.com/makewhatis/rhapsody/issues/90)) ([031659d](https://github.com/makewhatis/rhapsody/commit/031659d6ddeba471e2daadf7b685917874ad2849))
* **rhapsodyd:** print the room's recent tail in teams show (STUDIO-670) ([#64](https://github.com/makewhatis/rhapsody/issues/64)) ([4be4a87](https://github.com/makewhatis/rhapsody/commit/4be4a87e71556d4d6361a7b2eed5fe7a88974e33))
* show a teammate's queued count on the console card (STUDIO-805) ([#131](https://github.com/makewhatis/rhapsody/issues/131)) ([97f9fcc](https://github.com/makewhatis/rhapsody/commit/97f9fcc63e238f00f3ec33bd65332f09667a61c9))
* **store:** give the review watch set a restart-surviving home (STUDIO-711) ([#88](https://github.com/makewhatis/rhapsody/issues/88)) ([d57114e](https://github.com/makewhatis/rhapsody/commit/d57114e5fd4332af0423912b0533e17d8a231d55))
* the console shows the diff a run produced (STUDIO-749) ([#138](https://github.com/makewhatis/rhapsody/issues/138)) ([2647a46](https://github.com/makewhatis/rhapsody/commit/2647a46000f6cd22da78839548e7d0bf2ee653bf))
* **web,httpapi:** show the team in the app — roster, room, memory and an explicit enable flow (STUDIO-652) ([#55](https://github.com/makewhatis/rhapsody/issues/55)) ([b7bc0a4](https://github.com/makewhatis/rhapsody/commit/b7bc0a4fa445ab0d8f23e02427d5b43cfafa1880))
* **web:** add the console app shell, Jobs and Job-detail views (STUDIO-683) ([#74](https://github.com/makewhatis/rhapsody/issues/74)) ([e2d7fe7](https://github.com/makewhatis/rhapsody/commit/e2d7fe72b75c8f7a9076b8b38f18f8c88c748673))
* **web:** add the console design system — tokens, shell and shared components (STUDIO-682) ([#71](https://github.com/makewhatis/rhapsody/issues/71)) ([96f4c5b](https://github.com/makewhatis/rhapsody/commit/96f4c5be4841be63355d1495510116e65bf3fabb))
* **web:** add the console Trace live, failed and attempt-relay states (STUDIO-744) ([#104](https://github.com/makewhatis/rhapsody/issues/104)) ([52b33bb](https://github.com/makewhatis/rhapsody/commit/52b33bba26585c2e474a2d097597e3ce1def03b4))
* **web:** add the console Trace run-detail model (STUDIO-741) ([#100](https://github.com/makewhatis/rhapsody/issues/100)) ([a70082e](https://github.com/makewhatis/rhapsody/commit/a70082eaeda0adf5a95344218446b8cd250b4ea5))
* **web:** add the console Trace watch-tabs rail (STUDIO-745) ([#106](https://github.com/makewhatis/rhapsody/issues/106)) ([1233c02](https://github.com/makewhatis/rhapsody/commit/1233c02e8b01fcc4111ab32a2697623864735165))
* **web:** add the Jobs-home Needs you count and row trace-sparkline (STUDIO-743) ([#103](https://github.com/makewhatis/rhapsody/issues/103)) ([c46fbe5](https://github.com/makewhatis/rhapsody/commit/c46fbe50dc24a59acb8edfba12e0c55712f6e819))
* **web:** bring the console Trace run-detail header up to the prototype (STUDIO-763) ([#112](https://github.com/makewhatis/rhapsody/issues/112)) ([b2e616f](https://github.com/makewhatis/rhapsody/commit/b2e616f956c275b29d921120679fb12cafde7ee5))
* **web:** build the console's Memory page with reversible invalidation (STUDIO-685) ([#75](https://github.com/makewhatis/rhapsody/issues/75)) ([3c75c7f](https://github.com/makewhatis/rhapsody/commit/3c75c7ff360d5ccffd10dd01264f974f3ffa7952))
* **web:** build the manage-team form — teams.yaml as a form (STUDIO-686) ([#76](https://github.com/makewhatis/rhapsody/issues/76)) ([2756945](https://github.com/makewhatis/rhapsody/commit/2756945819ad51c1044c47c1bb799ddb250c8d3c))
* **web:** build the Teams console's typed, grouped, day-paged room (STUDIO-684) ([#73](https://github.com/makewhatis/rhapsody/issues/73)) ([3f0e35c](https://github.com/makewhatis/rhapsody/commit/3f0e35c1092242eacbb402097c8f5cd07aaba1f0))
* **web:** capabilities checklist in the per-project config screen (BO-14) ([5527e38](https://github.com/makewhatis/rhapsody/commit/5527e38458c6e3e96ad3c9108da428f631525038))
* **web:** capabilities checklist in the per-project config screen (BO-14) ([8850a03](https://github.com/makewhatis/rhapsody/commit/8850a034e1034422d952a80e0c782144ed5f12b1))
* **web:** keep a finished run's teammate on the console Trace (STUDIO-746) ([#108](https://github.com/makewhatis/rhapsody/issues/108)) ([a8a442e](https://github.com/makewhatis/rhapsody/commit/a8a442eb4fd648a1c3eaab8cdfbc51654d1b678e))
* **web:** make every Teams field editable in Settings, quorum first (STUDIO-667) ([#61](https://github.com/makewhatis/rhapsody/issues/61)) ([58eb9b0](https://github.com/makewhatis/rhapsody/commit/58eb9b00d5739844cc305d93fa136d4aee1f496e))
* **web:** make the Rhapsody Console the dashboard (STUDIO-687) ([#82](https://github.com/makewhatis/rhapsody/issues/82)) ([e08dbe2](https://github.com/makewhatis/rhapsody/commit/e08dbe2a77eeeca35204a140f8a1076ab25f4ad8))
* **web:** open a working WORKFLOW.md editor from the console's Settings (STUDIO-690) ([#78](https://github.com/makewhatis/rhapsody/issues/78)) ([620711a](https://github.com/makewhatis/rhapsody/commit/620711aed4d53bb688819c10ca314f68072a3efc))
* **web:** page the Jobs list past the newest 50 tickets (STUDIO-792) ([#124](https://github.com/makewhatis/rhapsody/issues/124)) ([87900ff](https://github.com/makewhatis/rhapsody/commit/87900ffc5b7e9a8c7089242122b5aa6faa92c081))
* **web:** reach Tools, Logs and Updates from the console's Settings (STUDIO-691) ([#81](https://github.com/makewhatis/rhapsody/issues/81)) ([34eb4e0](https://github.com/makewhatis/rhapsody/commit/34eb4e0f1f57e0daa5ce951edc41065e2e7e2365))
* **web:** read the manager's room answer back into the console (STUDIO-733) ([#107](https://github.com/makewhatis/rhapsody/issues/107)) ([7fb3187](https://github.com/makewhatis/rhapsody/commit/7fb318738d5cee0dc9d82db750e9801ff5860a94))
* **web:** rebuild the console run detail into the Trace three zones (STUDIO-742) ([#102](https://github.com/makewhatis/rhapsody/issues/102)) ([2d108f4](https://github.com/makewhatis/rhapsody/commit/2d108f49667dd1e649f4f2a8e56e4368d0cbdc29))
* **web:** render agent prose in the console as sanitized markdown (STUDIO-739) ([#96](https://github.com/makewhatis/rhapsody/issues/96)) ([40cb40c](https://github.com/makewhatis/rhapsody/commit/40cb40ce8138b70bb915c0f10c448d6b26b07e69))
* **web:** route the console to the shipped onboarding wizard on a fresh install (STUDIO-692) ([#80](https://github.com/makewhatis/rhapsody/issues/80)) ([f5e0349](https://github.com/makewhatis/rhapsody/commit/f5e0349caacdfd8185ba43dd8211da8903344ad2))
* **web:** say "reviewing" when an agent is doing a review (STUDIO-780) ([#117](https://github.com/makewhatis/rhapsody/issues/117)) ([70af3b4](https://github.com/makewhatis/rhapsody/commit/70af3b4add60c677c5c1920e65924836bbb816c5))


### Bug Fixes

* **agent,orchestrator:** actually kill the agent a stop says it stopped (STUDIO-840) ([#146](https://github.com/makewhatis/rhapsody/issues/146)) ([f08888b](https://github.com/makewhatis/rhapsody/commit/f08888bfdd7c9431d5380cf0fbeff190441ceb36))
* **agent:** emit SYMPHONY_RUN_ID so dispatched runs can post and retain (STUDIO-675) ([#68](https://github.com/makewhatis/rhapsody/issues/68)) ([7796434](https://github.com/makewhatis/rhapsody/commit/77964344c6b1c03c80365910d8189e31060e660e))
* **desktop:** render the Homebrew cask against a supported macOS version ([#115](https://github.com/makewhatis/rhapsody/issues/115)) ([f38e875](https://github.com/makewhatis/rhapsody/commit/f38e87584327b0f6a1cad1822fe293a71b18e75b))
* **docs:** correct rhapsodyd mcp binary name in root CLAUDE.md ([5e7d9f1](https://github.com/makewhatis/rhapsody/commit/5e7d9f1e6186d9c566eb8e76f3005fa1b5d320b8))
* **harness:** teach fake-claude to answer the BO-59 credential probe ([1af2c0e](https://github.com/makewhatis/rhapsody/commit/1af2c0e9d505fa23d7cefe258738c2730477443b))
* **orchestrator,httpapi:** stop one ticketless PR run-id voiding the lifecycle batch (STUDIO-831) ([#142](https://github.com/makewhatis/rhapsody/issues/142)) ([51d9117](https://github.com/makewhatis/rhapsody/commit/51d9117eb39001838dc0d547a35b1379a4f005fd))
* **orchestrator:** assign only work the dispatch gate would hold (STUDIO-672) ([#65](https://github.com/makewhatis/rhapsody/issues/65)) ([f4c7643](https://github.com/makewhatis/rhapsody/commit/f4c7643a3b373d8df7d84032268f91501bf531e9))
* **orchestrator:** back off a failing lifecycle lookup instead of retrying at poll rate (STUDIO-836) ([#144](https://github.com/makewhatis/rhapsody/issues/144)) ([daaa454](https://github.com/makewhatis/rhapsody/commit/daaa454b2443ca7e361046f903563e20f81b1586))
* **orchestrator:** create the review ticket through the parent's project tracker (STUDIO-677) ([#69](https://github.com/makewhatis/rhapsody/issues/69)) ([d87d343](https://github.com/makewhatis/rhapsody/commit/d87d343e9ce7c327535117d60c712122e8cd549e))
* **orchestrator:** deliver a reopening summons to the run it triggers (STUDIO-649) ([#53](https://github.com/makewhatis/rhapsody/issues/53)) ([db1aad0](https://github.com/makewhatis/rhapsody/commit/db1aad07364873f4e4977834f35874b41ba9f293))
* **orchestrator:** make GitHub-summons enrichment observable and cover fetch→apply (STUDIO-574) ([#37](https://github.com/makewhatis/rhapsody/issues/37)) ([34156b8](https://github.com/makewhatis/rhapsody/commit/34156b8bc53e132d6ba487554565c40e30a87d2b))
* **orchestrator:** refuse a console merge that can never land or that a reviewer blocked (STUDIO-784) ([#119](https://github.com/makewhatis/rhapsody/issues/119)) ([57c5644](https://github.com/makewhatis/rhapsody/commit/57c5644381ebdb5dd81bce85a7604209494bbf99))
* **orchestrator:** resolve the review quorum's PR by head branch when Linear has no attachment (STUDIO-674) ([#67](https://github.com/makewhatis/rhapsody/issues/67)) ([ab5ed16](https://github.com/makewhatis/rhapsody/commit/ab5ed16446420ad577eb79e28edec84e035aee75))
* **orchestrator:** serve /api/v1/state off the control loop so a tick cannot starve it (STUDIO-551) ([#40](https://github.com/makewhatis/rhapsody/issues/40)) ([02f265f](https://github.com/makewhatis/rhapsody/commit/02f265fd9f962599c78f0c803bab2a04c6bc1b9a))
* **orchestrator:** stop a review run rendering a prompt that tells it to merge (STUDIO-798) ([#127](https://github.com/makewhatis/rhapsody/issues/127)) ([6918e28](https://github.com/makewhatis/rhapsody/commit/6918e28b33a3ac60ce352b8d0c0ba110ecdac497))
* **orchestrator:** stop a test temp dir adopting an earlier run's leftovers (STUDIO-788) ([#121](https://github.com/makewhatis/rhapsody/issues/121)) ([7783635](https://github.com/makewhatis/rhapsody/commit/778363574a06cebc0fd5964dfe4de8e05b388ef9))
* **orchestrator:** stop github-summons enrichment starving the dispatch path (STUDIO-811) ([#133](https://github.com/makewhatis/rhapsody/issues/133)) ([844925b](https://github.com/makewhatis/rhapsody/commit/844925bb304a891a559524b7c73703f81130ab18))
* **orchestrator:** stop implementation capacity gating reviewer choice (STUDIO-800) ([#125](https://github.com/makewhatis/rhapsody/issues/125)) ([7472ca1](https://github.com/makewhatis/rhapsody/commit/7472ca1e749948428178b914fe79505d84557090))
* **orchestrator:** stop seven gh execs blocking a tokio worker thread (STUDIO-829) ([#141](https://github.com/makewhatis/rhapsody/issues/141)) ([cb5a49a](https://github.com/makewhatis/rhapsody/commit/cb5a49a00e4adb8fd5303bea3e3524a474d02b93))
* **orchestrator:** triage every configured project, not the slug-less account tracker (STUDIO-671) ([#63](https://github.com/makewhatis/rhapsody/issues/63)) ([3c41847](https://github.com/makewhatis/rhapsody/commit/3c4184700736e078ced93db03a324530c8d8fef5))
* **prompt:** stop telling a run to merge its own pull request ([#137](https://github.com/makewhatis/rhapsody/issues/137)) ([995edef](https://github.com/makewhatis/rhapsody/commit/995edef785ac1b5372cc88f0943b08c4442dd42e))
* **quorum:** review a HEAD, not a ticket — and retry a lost fan-out (STUDIO-822) ([#140](https://github.com/makewhatis/rhapsody/issues/140)) ([a55a418](https://github.com/makewhatis/rhapsody/commit/a55a4188ab0af43030f54a8e4193af03b56dbf8f))
* **web,httpapi:** count the Now strip over the store, not the loaded page (STUDIO-828) ([#143](https://github.com/makewhatis/rhapsody/issues/143)) ([f33c034](https://github.com/makewhatis/rhapsody/commit/f33c03418d17489c391dcf0796c2b0a3e80a62fb))
* **web,httpapi:** stop a ticketless PR review job wearing the ticket vocabulary (STUDIO-826) ([#139](https://github.com/makewhatis/rhapsody/issues/139)) ([e728266](https://github.com/makewhatis/rhapsody/commit/e72826645ffafdb399019dd666e399fa6c66f408))
* **web,orchestrator:** show the console why a merge is refused before the click (STUDIO-790) ([#123](https://github.com/makewhatis/rhapsody/issues/123)) ([f318df2](https://github.com/makewhatis/rhapsody/commit/f318df28ed436a098ea3a0b50f170c6a1e71c341))
* **web:** keep the Jobs list polling so it cannot outlive its own header (STUDIO-791) ([#122](https://github.com/makewhatis/rhapsody/issues/122)) ([cc8d5e3](https://github.com/makewhatis/rhapsody/commit/cc8d5e331fedea0311ac1d1043f1b8e2f13dbd81))
* **web:** label a past-tense handoff heading as How verified, not Notes (STUDIO-764) ([#109](https://github.com/makewhatis/rhapsody/issues/109)) ([080388c](https://github.com/makewhatis/rhapsody/commit/080388cf8f933516ca9889ee653fc3bb16767730))
* **web:** move the console Trace watch-tabs into their own run-scoped zone (STUDIO-766) ([#110](https://github.com/makewhatis/rhapsody/issues/110)) ([e2a7b0e](https://github.com/makewhatis/rhapsody/commit/e2a7b0ec5abb15a7685deaad61c6acaa3598fdad))
* **web:** restore the desktop titlebar chrome the console dropped (STUDIO-701) ([#83](https://github.com/makewhatis/rhapsody/issues/83)) ([18df4ed](https://github.com/makewhatis/rhapsody/commit/18df4ed0f2a0923985e24ba456858a55af7238ed))
* **web:** retry the Teams version gate until the daemon answers (STUDIO-665) ([#60](https://github.com/makewhatis/rhapsody/issues/60)) ([a365214](https://github.com/makewhatis/rhapsody/commit/a365214dfa84acd41198aa89ecdb2e5291fd66cf))
* **web:** route the console's external links through the openExternal seam (STUDIO-765) ([#111](https://github.com/makewhatis/rhapsody/issues/111)) ([fadbf8b](https://github.com/makewhatis/rhapsody/commit/fadbf8bd3eeb28fc6d4b0dafbae624073c903406))
* **web:** route the console's Teams item to the room it was built for (STUDIO-687) ([#79](https://github.com/makewhatis/rhapsody/issues/79)) ([8709e1f](https://github.com/makewhatis/rhapsody/commit/8709e1f41c924ef93773d190f1d3d25c55c472e6))
* **web:** scroll the run-detail step spine in place, not the page (STUDIO-821) ([#135](https://github.com/makewhatis/rhapsody/issues/135)) ([3acd352](https://github.com/makewhatis/rhapsody/commit/3acd3527e159d63b0a71ae1806baee899c3269ad))
* **web:** stop generic class names colliding on the run-detail card (STUDIO-817) ([#134](https://github.com/makewhatis/rhapsody/issues/134)) ([d25b4e5](https://github.com/makewhatis/rhapsody/commit/d25b4e5e4bd0f86c79022a6e45b4ca953ff7bcb9))
* **web:** stop the Jobs-list playhead colliding with the Now banner rule (STUDIO-771) ([#113](https://github.com/makewhatis/rhapsody/issues/113)) ([a388e88](https://github.com/makewhatis/rhapsody/commit/a388e881c65b135384835329ddc26bdc5c158328))

## [0.3.3](https://github.com/makewhatis/rhapsody/compare/v0.3.2...v0.3.3) (2026-08-15)


### Bug Fixes

* null attachment fields no longer make a project invisible to the poller (STUDIO-408) ([#28](https://github.com/makewhatis/rhapsody/issues/28)) ([f00bb27](https://github.com/makewhatis/rhapsody/commit/f00bb276d23d0b2449da6039f28feddb201e0713))

## [0.3.2](https://github.com/makewhatis/rhapsody/compare/v0.3.1...v0.3.2) (2026-08-13)


### Features

* **config:** add capabilities field mirroring labels (BO-10) ([131bbc8](https://github.com/makewhatis/rhapsody/commit/131bbc81de80244f05cb957b6083f9b4e7fca3e0))

## [0.3.1](https://github.com/makewhatis/rhapsody/compare/v0.3.0...v0.3.1) (2026-07-26)


### Bug Fixes

* classify a clean exit into a configured review state as completed ([#18](https://github.com/makewhatis/rhapsody/issues/18)) ([7a0edf8](https://github.com/makewhatis/rhapsody/commit/7a0edf8c85a582737b885c7d2aea78f1cfddd4ca))

## [0.3.0](https://github.com/makewhatis/rhapsody/compare/v0.2.2...v0.3.0) (2026-07-26)


### Features

* add Claude Opus 5 as the default model and refresh the model picker ([#16](https://github.com/makewhatis/rhapsody/issues/16)) ([536f1bf](https://github.com/makewhatis/rhapsody/commit/536f1bfc65deca3c28ace74878194c4da0fe9f20))

## [0.2.2](https://github.com/makewhatis/rhapsody/compare/v0.2.1...v0.2.2) (2026-07-21)


### Bug Fixes

* grant core:window:allow-start-dragging so the window can be dragged ([#13](https://github.com/makewhatis/rhapsody/issues/13)) ([1677443](https://github.com/makewhatis/rhapsody/commit/16774439318d1f7c7d1b23b28d639af1ad170f86))

## [0.2.1](https://github.com/makewhatis/rhapsody/compare/v0.2.0...v0.2.1) (2026-07-21)


### Bug Fixes

* wire the native folder/file picker in Settings via tauri-plugin-dialog ([#11](https://github.com/makewhatis/rhapsody/issues/11)) ([6795deb](https://github.com/makewhatis/rhapsody/commit/6795debe6063625efb448a97b703d594024d0bc2))
* write rotating daemon logs to logging.dir (make the Logs path setting real) ([#10](https://github.com/makewhatis/rhapsody/issues/10)) ([fc2d715](https://github.com/makewhatis/rhapsody/commit/fc2d715d5f0fe05c295c3fa2610c5948f241111d))

## [0.2.0](https://github.com/makewhatis/rhapsody/compare/v0.1.0...v0.2.0) (2026-07-18)


### Features

* **crates:** agent abstraction + humanize + fake backend [TRA-208] ([cb1c14a](https://github.com/makewhatis/rhapsody/commit/cb1c14a04323c7051660b3c9e1cd9751eb4e8591))
* **crates:** claude backend — args, parse, billing, mcpinject [TRA-210] ([63595a6](https://github.com/makewhatis/rhapsody/commit/63595a64c26c50b63a6dc4a8c30a769ebc9683d9))
* **crates:** claude runner + fake-claude fixture gate — closes P4 [TRA-212] ([d22e6ec](https://github.com/makewhatis/rhapsody/commit/d22e6ec86dc24b3ee4c4ec628a3a2fd828070f53))
* **crates:** config raw model + Decode (rhapsody-config) [TRA-195] ([95ea5db](https://github.com/makewhatis/rhapsody/commit/95ea5db3d3288bb7e09fe8afaccafaa36040cfd8))
* **crates:** Encode + effective-config goldens — the P1 gate [TRA-201] ([2cecb7c](https://github.com/makewhatis/rhapsody/commit/2cecb7c992094dcd96dc03e27ae8e290a69dcc6f))
* **crates:** file tracker adapter — JSON-backed Tracker parity [TRA-203] ([6c8b287](https://github.com/makewhatis/rhapsody/commit/6c8b287bc88adbd845b91bc942c5f848e097e89c))
* **crates:** full store parity — trait, CRUD, queries, retention, round-trip [TRA-199] ([32938b8](https://github.com/makewhatis/rhapsody/commit/32938b84b51efb07484eece3dbcade765e5c5a17))
* **crates:** harness-fixtures loader + red-on-drift canary [TRA-191] ([768f30c](https://github.com/makewhatis/rhapsody/commit/768f30c98e4fea920fea40483e79b707fe971543))
* **crates:** httpapi server core + web embed + /api/v1/state [TRA-223] ([a109078](https://github.com/makewhatis/rhapsody/commit/a109078a3e2798609490c90560076f7dad43c5f0))
* **crates:** linear adapter — client, query, errors, normalize, tracing [TRA-204] ([bc8603f](https://github.com/makewhatis/rhapsody/commit/bc8603feca8ea53d4f7f52e42d66e37ce18ccdfb))
* **crates:** linear reads — candidates, backlog, by-ids/states, projects, viewer [TRA-205] ([21ae7a9](https://github.com/makewhatis/rhapsody/commit/21ae7a9b18c10699a89c3de71fa49b221f3d9910))
* **crates:** linear writes + stub gate — close the P3 gate [TRA-206] ([c3ea971](https://github.com/makewhatis/rhapsody/commit/c3ea9710a8ea9c3f201773203baa489182c4a42a))
* **crates:** mcp facade — rmcp stdio server + read tools [TRA-224] ([#36](https://github.com/makewhatis/rhapsody/issues/36)) ([1088e8d](https://github.com/makewhatis/rhapsody/commit/1088e8d0b7c1c55742f5c103705b48d39dbbc1e0))
* **crates:** orchestrator control loop + reload + stop + warnings [TRA-219] ([#42](https://github.com/makewhatis/rhapsody/issues/42)) ([60be42b](https://github.com/makewhatis/rhapsody/commit/60be42b0eb45f6df4630a8a35470072b5cbd123a))
* **crates:** orchestrator core state + effective config [TRA-213] ([4028d51](https://github.com/makewhatis/rhapsody/commit/4028d51649736255c945c75f526fdfc6b5bf551e))
* **crates:** orchestrator persistence + snapshot + reads [TRA-216] ([3eff55a](https://github.com/makewhatis/rhapsody/commit/3eff55af4743ba71cf41dcbffb341a19ddc57fcc))
* **crates:** orchestrator retry + recovery + reconcile [TRA-217] ([#33](https://github.com/makewhatis/rhapsody/issues/33)) ([c2e1fbf](https://github.com/makewhatis/rhapsody/commit/c2e1fbf1422a5be157f9d6081b3cafecc8eeec48))
* **crates:** orchestrator selection + claim — eligibility, slots, claim modes [TRA-214] ([951f2c1](https://github.com/makewhatis/rhapsody/commit/951f2c16bd3c767b8da4d72d32a9f1ab59649ae4))
* **crates:** port core domain types (rhapsody-core) [TRA-192] ([6c689e5](https://github.com/makewhatis/rhapsody/commit/6c689e50f99c9c2a5f908423980034d6299c22e4))
* **crates:** Resolve defaults + $VAR/path normalization (rhapsody-config) [TRA-198] ([31725f4](https://github.com/makewhatis/rhapsody/commit/31725f432deb2eeac950018ea0484902cda0259b))
* **crates:** rhapsody-store schema parity + open modes [TRA-197] ([2fa7a27](https://github.com/makewhatis/rhapsody/commit/2fa7a27292c8323e72c6e06361e016bb98acb705))
* **crates:** rhapsodyd daemon assembly + boot gate [TRA-229] ([#48](https://github.com/makewhatis/rhapsody/issues/48)) ([70aa7ff](https://github.com/makewhatis/rhapsody/commit/70aa7ff2a1931a82a6c8b4bd33b348c8b1047353))
* **crates:** scaffold cargo workspace, empty crates, CI (R1) [TRA-187] ([e255129](https://github.com/makewhatis/rhapsody/commit/e25512932afa129db997ad6918578fc367b2de3e))
* **crates:** strict Liquid prompt rendering (rhapsody-config) [TRA-196] ([52b6839](https://github.com/makewhatis/rhapsody/commit/52b6839ec723fdf50a50bb3013cfbcb8c505a38e))
* **crates:** Tracker trait + factory + fake adapter [TRA-202] ([fcfb72b](https://github.com/makewhatis/rhapsody/commit/fcfb72b9d27b8a33946a27666ac39040e8b7cd5a))
* **crates:** Validate + ResolveProjects (rhapsody-config) [TRA-200] ([e57d9a4](https://github.com/makewhatis/rhapsody/commit/e57d9a44bc9f3b1ad21966bdf742c462a0d6f045))
* **crates:** worker + agent updates + workspace GC [TRA-215] ([ccab24a](https://github.com/makewhatis/rhapsody/commit/ccab24a429175ca3652b44802050e1c7e8951796))
* **crates:** WORKFLOW.md loader + save (workflow module) [TRA-193] ([c64ffa8](https://github.com/makewhatis/rhapsody/commit/c64ffa8dab6948de0b25e13e318fa0c2009e1261))
* **crates:** workspace gc + gtguard [TRA-211] ([0f6d951](https://github.com/makewhatis/rhapsody/commit/0f6d951a626fc70d60975dfbe56ce0221c60f5e2))
* **crates:** workspace git layer — repo, safety, sanitize [TRA-207] ([a2b92d4](https://github.com/makewhatis/rhapsody/commit/a2b92d472398c3f6809634e3f6cff94d5cb0e7ef))
* **crates:** workspace manager + hooks + labeler [TRA-209] ([2292a0e](https://github.com/makewhatis/rhapsody/commit/2292a0ec3241a326da076ad0fa0e760933e9be12))
* **desktop:** supervisor + apiproxy + tooldirs + fakedaemon (P7-D2) [TRA-232] ([#46](https://github.com/makewhatis/rhapsody/issues/46)) ([f9eeda4](https://github.com/makewhatis/rhapsody/commit/f9eeda4e048e2ba9c9720a6a1767d525136b81c1))
* **harness:** capture pipeline + committed golden parity fixtures [TRA-190] ([0ecf194](https://github.com/makewhatis/rhapsody/commit/0ecf1942a91f32173fec70c6bfc3071567d23a29))
* **harness:** commit Go-written DB fixture from capture [TRA-194] ([ad34cf5](https://github.com/makewhatis/rhapsody/commit/ad34cf55053eb54bc4f7f23e7373ae556b99422e))
* **harness:** fake-claude + scripted Linear GraphQL stub server [TRA-189] ([bc15795](https://github.com/makewhatis/rhapsody/commit/bc157950af07579ee398e6613eb3492eb51ce506))
* **web:** import Symphony dashboard + wire web CI job [TRA-188] ([2fab907](https://github.com/makewhatis/rhapsody/commit/2fab9072dae917918380f368a11eb27d3ce8044c))


### Bug Fixes

* **crates:** F1 self-review — flag ParseBool, LogSource thread exit, lifetime ctx [TRA-229] ([#49](https://github.com/makewhatis/rhapsody/issues/49)) ([45e0ae2](https://github.com/makewhatis/rhapsody/commit/45e0ae2567a7253484deb57537da0d48f7ff2f76))
* **crates:** preserve web-dist anchor across builds; test Server::serve [TRA-223] ([48ba387](https://github.com/makewhatis/rhapsody/commit/48ba387d6d0dfd6cd3d34e21a47fe71ee0cdb7f7))
* **desktop:** strip hop-by-hop proxy headers + drain healthz body (P7-D2 self-review) [TRA-232] ([#47](https://github.com/makewhatis/rhapsody/issues/47)) ([e1693ac](https://github.com/makewhatis/rhapsody/commit/e1693ac10af594e7363c2a1f2a5adf8fc1324523))
* **dmg:** detach a stale /Volumes/&lt;volname&gt; before packaging ([#75](https://github.com/makewhatis/rhapsody/issues/75)) ([ea89006](https://github.com/makewhatis/rhapsody/commit/ea89006ef72e7245b06e71095fc45120750b39b3))
* **dmg:** package via image+ditto so `make dmg` works on macOS 15+ ([#76](https://github.com/makewhatis/rhapsody/issues/76)) ([90c31bf](https://github.com/makewhatis/rhapsody/commit/90c31bf36c549646539925c4060cc08cf7aca0fb))
* **orchestrator:** daemon auto-parks ticket on HANDOFF (review-gated loop fix) ([#60](https://github.com/makewhatis/rhapsody/issues/60)) ([255463e](https://github.com/makewhatis/rhapsody/commit/255463e84e8fbb6ce7c675461ee2012ba9666fa9))
* **prompt:** review-gated handoff (move ticket to In Review, no self-merge) ([#58](https://github.com/makewhatis/rhapsody/issues/58)) ([2482b0e](https://github.com/makewhatis/rhapsody/commit/2482b0ed0120ddf38dbcb2eb32a0bcbae78ad650))
* **web:** use --tx-2 (not the --muted bg token) for secondary text ([#78](https://github.com/makewhatis/rhapsody/issues/78)) ([ffccaed](https://github.com/makewhatis/rhapsody/commit/ffccaed6a170a7705bfdac2b37fd5cac810dba2b))
