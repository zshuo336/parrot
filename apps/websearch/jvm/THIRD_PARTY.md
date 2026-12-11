# Third-party code and resources in Websearch JVM

`META-INF/bundled.cdx.json` lists the four upstream JARs embedded in
`websearch-jvm-1.0.0.jar` by Maven coordinate, version, SPDX license and SHA-256.
The build checks the inventory and digests before compiling. Scala, Akka and
the Parrot JVM gateway come from the host classpath.

- `com.huaban:jieba-analysis:1.0.2` supplies the tokenizer, its dictionary
  (`dict.txt`) and its emission probabilities (`prob_emit.txt`). The vendored
  Maven Central JAR declares Apache-2.0 in its embedded POM. [Jieba Analysis](https://github.com/huaban/jieba-analysis)
- `org.tomlj:tomlj:1.1.1` supplies the TOML parser under Apache-2.0. [TOMLJ](https://github.com/tomlj/tomlj)
- `org.antlr:antlr4-runtime:4.11.1` supplies the parser runtime under BSD-3-Clause. [ANTLR](https://github.com/antlr/antlr4/tree/4.11.1)
- `org.checkerframework:checker-qual:3.21.2` supplies the qualifier annotations under MIT. [Checker Framework](https://checkerframework.org/)

The component carries the Apache and ANTLR license texts and Checker Framework's
original copyright and MIT license under `META-INF/licenses/`. The Parrot code
is licensed under AGPL-3.0-only, with its license text in `META-INF/LICENSE`.
