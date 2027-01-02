//! Drives a vmm by hand, without a cluster: `worker/vmm/examples/drive.rs` of the patches, which can also
//! remove a memory. `../one-server.sh` uses it.

use std::io::Write as _;
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use virtax_host_module::{Control, MemoryLayerName, MemoryName, RegionName};
use virtax_machine::{Bytes, proto as machine};
use virtax_vmm::vmm_client::VmmClient;
use virtax_vmm::*;

#[derive(Parser)]
struct Flags {
    /// The vmm's socket.
    #[arg(long)]
    orders: PathBuf,
    #[command(subcommand)]
    does: Does,
}

#[derive(Subcommand)]
enum Does {
    /// Makes an empty memory in this server's host module.
    Memory {
        name: String,
        mib: u64,
    },
    /// Removes a memory made by `memory`, which nobody uses any more: `region` is what that said.
    Forget {
        region: String,
    },
    /// Starts a machine by kernel, its console followed until it ends.
    Start {
        #[arg(long)]
        kernel: String,
        #[arg(long)]
        root: String,
        #[arg(long)]
        memory: String,
        #[arg(long)]
        mib: u64,
        #[arg(long, default_value_t = 4)]
        cpus: u32,
        #[arg(long)]
        most: Option<u32>,
        /// How many processors it has room to borrow.
        #[arg(long, default_value_t = 0)]
        borrows: u32,
        /// Of how many lenders at once, an equal share of them of each.
        #[arg(long, default_value_t = 1)]
        lenders: u32,
        #[arg(long)]
        tap: Option<String>,
        #[arg(long, default_value = "192.168.77.2")]
        address: String,
        #[arg(long, default_value = "")]
        words: String,
    },
    /// Waits for a machine to lend processors to, and says where.
    Lend {
        at: String,
        memory: String,
        secret: String,
    },
    /// Gives the machine more processors, which run at the server that waits at `address`.
    Borrow {
        address: String,
        secret: String,
        processors: u32,
        #[arg(long)]
        unsettled: bool,
        /// The lender's name.
        #[arg(long, default_value = "away")]
        from: String,
    },
    /// To one lender, or to all.
    GiveBack {
        #[arg(long)]
        from: Option<String>,
    },
    Crossings,
    Resize {
        cpus: u32,
    },
    Stop,
}

/// 32 bytes from 64 hexadecimal digits.
fn secret(digits: &str) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(digits.len() == 64, "a secret is 64 hexadecimal digits");
    (0..32)
        .map(|index| Ok(u8::from_str_radix(&digits[index * 2..index * 2 + 2], 16)?))
        .collect()
}

fn forget(region: &str) -> anyhow::Result<()> {
    let name = RegionName::try_from(region.to_owned())?;
    Control::open()?
        .remove(&name)?
        .map_err(|failure| anyhow::anyhow!("{failure:?}"))?;
    Ok(())
}

fn memory(name: &str, mib: u64) -> anyhow::Result<()> {
    let control = Control::open()?;
    let size = Bytes(mib << 20);
    let own = MemoryLayerName::try_from(format!("{name}-own"))?;
    let region = control
        .create(size, &[], &own)?
        .map_err(|failure| anyhow::anyhow!("{failure:?}"))?;
    control
        .map(
            &region.name,
            &MemoryName::try_from(name.to_owned())?,
            Bytes(0),
        )?
        .map_err(|failure| anyhow::anyhow!("{failure:?}"))?;
    println!("{}", region.name);
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let Flags { orders, does } = Flags::parse();
    if let Does::Memory { name, mib } = &does {
        return memory(name, *mib);
    }
    if let Does::Forget { region } = &does {
        return forget(region);
    }
    let channel = tonic::transport::Endpoint::try_from("http://vmm")?
        .connect_with_connector(tower::service_fn(move |_| {
            let orders = orders.clone();
            async move {
                Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(
                    tokio::net::UnixStream::connect(orders).await?,
                ))
            }
        }))
        .await?;
    let mut vmm = VmmClient::new(channel);
    let began = std::time::Instant::now();
    match does {
        Does::Memory { .. } | Does::Forget { .. } => {}
        Does::Start {
            kernel,
            root,
            memory,
            mib,
            cpus,
            most,
            borrows,
            lenders,
            tap,
            address,
            words,
        } => {
            let bytes = mib << 20;
            let (_typing, typed) = tokio::sync::mpsc::channel(1);
            let mut console = vmm
                .console(tokio_stream::wrappers::ReceiverStream::new(typed))
                .await?
                .into_inner();
            let mut command_line =
                String::from("console=ttyS0 root=/dev/vda rw init=/init panic=-1");
            if tap.is_some() {
                command_line.push_str(&format!(" virtax_address={address}"));
            }
            command_line.push_str(&format!(" {words}"));
            vmm.take(TakeRequest {
                machine: Some(machine::Machine {
                    id: "straddle".into(),
                    cpus,
                    memory: bytes,
                    most: Some(machine::Most {
                        cpus: most.unwrap_or(cpus),
                        memory: bytes,
                    }),
                    blocks: vec![machine::Block {
                        name: "root".into(),
                        volume: "root".into(),
                    }],
                    boot: Some(machine::Boot {
                        by: machine::boot::By::Kernel.into(),
                        block: "root".into(),
                    }),
                    nets: tap
                        .iter()
                        .map(|_| machine::Net {
                            name: "eth0".into(),
                            address: address.clone(),
                        })
                        .collect(),
                }),
                fittings: Some(Fittings {
                    boot: Some(fittings::Boot::Kernel(KernelBoot {
                        kernel,
                        command_line,
                        initramfs: None,
                    })),
                    taps: tap
                        .iter()
                        .map(|tap| Tap {
                            net: "eth0".into(),
                            tap: tap.clone(),
                            largest: None,
                        })
                        .collect(),
                    memory: Some(memory),
                    borrows,
                    lenders,
                    files: vec![File {
                        block: "root".into(),
                        file: root,
                    }],
                    ..Default::default()
                }),
            })
            .await?;
            vmm.start(StartRequest::default()).await?;
            let mut out = std::io::stdout();
            while let Some(characters) = console.message().await? {
                out.write_all(&characters.bytes)?;
                out.flush()?;
            }
        }
        Does::Lend {
            at,
            memory,
            secret: digits,
        } => {
            let answer = vmm
                .lend(LendRequest {
                    at,
                    memory,
                    secret: secret(&digits)?,
                    seen: None,
                })
                .await?;
            println!("{}", answer.into_inner().address);
        }
        Does::Borrow {
            address,
            secret: digits,
            processors,
            unsettled,
            from,
        } => {
            let straddling = vmm
                .borrow(BorrowRequest {
                    address,
                    secret: secret(&digits)?,
                    processors,
                    unsettled,
                    from,
                })
                .await?
                .into_inner();
            println!(
                "borrowed {:?} in {:?}",
                straddling.borrowed,
                began.elapsed()
            );
        }
        Does::GiveBack { from } => {
            vmm.give_back(GiveBackRequest { from }).await?;
            println!("given back in {:?}", began.elapsed());
        }
        Does::Crossings => {
            println!(
                "{:?}",
                vmm.crossings(CrossingsRequest {}).await?.into_inner()
            );
        }
        Does::Resize { cpus } => {
            vmm.resize(ResizeRequest {
                cpus: Some(cpus),
                memory: None,
            })
            .await?;
            println!("{cpus} processors in {:?}", began.elapsed());
        }
        Does::Stop => {
            vmm.stop(StopRequest { grace: Some(0.0) }).await?;
        }
    }
    Ok(())
}
