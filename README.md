# Thubo

[![CI](https://img.shields.io/github/actions/workflow/status/Mallets/thubo/ci.yaml?branch=main)](https://github.com/Mallets/thubo/actions?query=workflow:CI+branch:main)
[![docs.rs](https://img.shields.io/docsrs/thubo)](https://docs.rs/thubo/latest/thubo/)
[![Release](https://img.shields.io/crates/v/thubo)](https://crates.io/crates/thubo)
[![License](https://img.shields.io/badge/License-EPL%202.0-blue)](https://choosealicense.com/licenses/epl-2.0/)
[![License](https://img.shields.io/badge/License-Apache%202.0-blue.svg)](https://opensource.org/licenses/Apache-2.0)

Thubo is a high-performance TX/RX network pipeline featuring strict priority scheduling, automatic batching, and message fragmentation. It’s designed for applications that require predictable, priority-based message delivery, even under heavy load.

This is especially useful for protocols prone to head-of-line blocking (e.g., TCP/TLS), where a single large, low-priority message might otherwise delay urgent messages.

## Why Thubo?

- ⚡ **Strict Priority Scheduling**: high-priority messages preempt lower-priority flows.
- 📦 **Automatic Batching**: maximizes throughput without manual tuning.
- 🔀 **Message Fragmentation**: prevents head-of-line blocking by splitting large messages.
- ⚙️ **Configurable Congestion Control**: do not block on data that may get stale.

## Overview

The diagram below illustrates the TX/RX network pipeline in operation, using all 4 priority queues (*High, Medium, Low, Background*).

```mermaid
flowchart TB
    subgraph send["Application send · User code"]
        direction LR
        B1["B1 · t0"]
        L1["L1 · t1"]
        M1["M1 · t2"]
        H1["H1 · t3"]
        H2["H2 · t4"]
    end

    subgraph tx["TX pipeline · Thubo"]
        subgraph queues["Priority queues · Fragmentation"]
            high["P0 · High<br/>H1, H2"]
            medium["P1 · Medium<br/>M1a, M1b"]
            low["P2 · Low<br/>L1a, L1b"]
            background["P3 · Background<br/>B1a, B1b, B1c"]
        end
        scheduler["Strict priority scheduling<br/>Batching"]
        high --> scheduler
        medium --> scheduler
        low --> scheduler
        background --> scheduler
    end

    B1 --> background
    L1 --> low
    M1 --> medium
    H1 --> high
    H2 --> high

    network["Network"]
    scheduler --> network

    subgraph rx["RX pipeline · Thubo"]
        reassembly["Reassemble fragments"]
        delivery["Deliver by priority"]
        reassembly --> delivery
    end

    network --> reassembly
    delivery --> receive["Application receive · User code<br/>H1 → H2 → M1 → L1 → B1"]

    classDef highPriority fill:#fee2e2,stroke:#b91c1c,color:#450a0a
    classDef mediumPriority fill:#fef3c7,stroke:#b45309,color:#451a03
    classDef lowPriority fill:#dbeafe,stroke:#1d4ed8,color:#172554
    classDef backgroundPriority fill:#f3e8ff,stroke:#7e22ce,color:#3b0764
    class H1,H2,high highPriority
    class M1,medium mediumPriority
    class L1,low lowPriority
    class B1,background backgroundPriority
```

In this example, the TX pipeline pulls fragments in the order below. The RX pipeline
receives the same stream; H1 and H2 are batched together.

```mermaid
flowchart LR
    B1a --> B1b --> L1a --> M1a --> batch["H1 + H2<br/>Single batch"] --> M1b --> L1b --> B1c
```

See the [crate documentation](https://docs.rs/thubo/latest/thubo/) for a more detailed explanation.

## Quick Start

```rust
use thubo::*;
use tokio::net::TcpStream;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Create a TCP connection
    let stream = TcpStream::connect("127.0.0.1:8080").await?;
    let (reader, writer) = stream.into_split();

    // Create bidirectional Thubo channel
    let (mut sender, sender_task) = thubo::sender(writer).build();
    let (mut receiver, receiver_task) = thubo::receiver(reader).build();

    // Send a message with default QoS
    sender.send(Bytes::from("my payload")).await?;

    // Receive messages in priority order
    let (msg, qos): (Bytes, QoS) = receiver.recv().await?;
    println!("Received message with QoS: {:?}", qos);

    Ok(())
}
```

## Performance

Thubo can batch tens of millions of small messages per second and saturate multi-gigabit networks.
The figure below shows the median throughput, with error bars representing the confidence interval, measured in messages per second (msg/s) and bits per second (bit/s).
The y-axis is logarithmic.

![plot](content/throughput.svg "Throughput test")

Thubo also achieves sub-millisecond latency, with ping times of a few tens of microseconds.
The figure below shows the median latency, with error bars indicating the confidence interval.
The y-axis is logarithmic.

![plot](content/latency.svg "Latency test")
