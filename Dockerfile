### Compile Stage

FROM docker.io/rust:1.100 AS builder
WORKDIR /usr/src/gitore
COPY . .
RUN apt-get update && apt-get install -y librocksdb9.1 librocksdb-dev llvm llvm-dev clang libclang-dev
RUN cargo install --locked --path .

### Release Stage

FROM docker.io/debian:trixie
RUN apt-get update && apt-get install -y git && apt-get clean
COPY --from=builder /usr/local/cargo/bin/gitore /usr/local/bin/gitore
ENTRYPOINT ["/usr/local/bin/gitore"]
