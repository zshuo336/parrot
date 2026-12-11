# Rebuild this Parrot JVM gateway

The gateway JAR contains its Java and Scala sources, Maven build definition,
runtime resources, test sources, wire fixtures and AGPL-3.0-only license.
Use JDK 21 and Maven. From an empty directory, extract the project and run
its tests and build.

```sh
jar xf /path/to/parrot-protocol-jvm-0.1.0.jar META-INF/parrot/source
jar xf META-INF/parrot/source/parrot-protocol-jvm-0.1.0-sources.jar
cd interop/jvm
mvn -s settings-central.xml package
```

The result is `target/parrot-protocol-jvm-0.1.0.jar`. Maven resolves the
external dependencies from Maven Central or its local cache. The packaged
`META-INF/parrot/runtime.cdx.json` lists sources for the runtime dependencies.
