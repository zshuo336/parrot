#!/usr/bin/env bash
# ============================================================================
#  build.sh —— websearch jvm 检索组件构建（同 crawler-lab/jvm 模式）
#
#  产物：apps/websearch/jvm/target/websearch-jvm-1.0.0.jar（包含分词与配置依赖）
#  classpath 含 lib/jieba-analysis-1.0.2.jar（中文分词——child-first 数据源）
# ============================================================================
set -euo pipefail
cd "$(dirname "$0")"

M2="${HOME}/.m2/repository"
V_SCALA=2.13.16
V_AKKA=2.6.20
SCALA_LIB="$M2/org/scala-lang/scala-library/$V_SCALA/scala-library-$V_SCALA.jar"
SCALA_CMP="$M2/org/scala-lang/scala-compiler/$V_SCALA/scala-compiler-$V_SCALA.jar"
SCALA_REF="$M2/org/scala-lang/scala-reflect/$V_SCALA/scala-reflect-$V_SCALA.jar"
AKKA_TYPED="$M2/com/typesafe/akka/akka-actor-typed_2.13/$V_AKKA/akka-actor-typed_2.13-$V_AKKA.jar"
AKKA_CLASSIC="$M2/com/typesafe/akka/akka-actor_2.13/$V_AKKA/akka-actor_2.13-$V_AKKA.jar"
GW_JAR="../../../interop/jvm/target/parrot-protocol-jvm-0.1.0.jar"

for j in "$SCALA_CMP" "$SCALA_LIB" "$SCALA_REF" "$AKKA_TYPED" "$AKKA_CLASSIC" "$GW_JAR"; do
  [ -f "$j" ] || { echo "缺依赖：$j（gw jar 先 make build-jvm）"; exit 1; }
done

mkdir -p target
# Resolve the parser dependencies into a private directory for this build.
BUILD_DIR=$(mktemp -d "$PWD/target/build.XXXXXX")
trap 'rm -rf "$BUILD_DIR"' EXIT
mkdir "$BUILD_DIR/classes"
mvn -q -s ../../../interop/jvm/settings-central.xml -f config-dependencies.pom.xml org.apache.maven.plugins:maven-dependency-plugin:3.8.1:copy-dependencies \
  -DincludeScope=runtime -DoutputDirectory="$BUILD_DIR/config-libs"
python3 bundle_dependencies.py "$BUILD_DIR"
BUNDLED_JARS=("$BUILD_DIR"/verified/*.jar)
BUNDLED_CP=$(IFS=:; echo "${BUNDLED_JARS[*]}")
echo "==> scalac 编译 websearch.search.SearchComponent"
java -cp "$SCALA_CMP:$SCALA_LIB:$SCALA_REF" scala.tools.nsc.Main \
  -usejavacp -encoding UTF-8 \
  -classpath "$AKKA_TYPED:$AKKA_CLASSIC:$GW_JAR:$BUNDLED_CP" \
  -d "$BUILD_DIR/classes" \
  src/main/scala/websearch/search/*.scala

echo "==> 打 fat jar"
cp ../../../LICENSE "$BUILD_DIR/classes/META-INF/LICENSE"
# The JDK otherwise inserts its patch version into Created-By.
printf 'Manifest-Version: 1.0\nCreated-By: Parrot Websearch\n\n' > "$BUILD_DIR/manifest.mf"
jar --create --manifest "$BUILD_DIR/manifest.mf" --file "$BUILD_DIR/websearch-jvm-1.0.0.jar" --date=2020-01-01T00:00:00Z -C "$BUILD_DIR/classes" .
mv "$BUILD_DIR/websearch-jvm-1.0.0.jar" target/websearch-jvm-1.0.0.jar
ls -la target/websearch-jvm-1.0.0.jar
echo "✓ apps/websearch/jvm/target/websearch-jvm-1.0.0.jar（含 jieba+词典）"
