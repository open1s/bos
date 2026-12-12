//! Resource Abstract Definition layer.

#![warn(missing_docs)]

pub mod action;
pub mod client;
pub mod debug;
pub mod discovery;
pub mod error;
pub mod explorer;
pub mod handler;
pub mod manager;
pub mod meta;
pub mod net;
pub mod platform;
pub mod policy;
pub mod resource;
pub mod tool;
pub mod transport;

pub use action::{
    ResourceAction, ResourceEvent, ResourceOutput, decode_action, decode_output, encode_action,
    encode_output,
};
pub use client::{Resource, ResourceClient};
pub use debug::init_logging;
pub use discovery::{DISCOVERY_TOPIC, LoadSnapshot, NodeAnnounce};
pub use error::{ResourceError, Result};
pub use explorer::{Explorer, Row, handler_for};
pub use handler::ResourceHandler;
pub use manager::ResourceManager;
pub use meta::{ResourceInfo, ResourceMeta, ResourceStateLabel, ResourceType};
pub use net::Net;
pub use net::router::{RelayResource, RelayTransport};
pub use platform::{Os, Terminate};
pub use policy::{Effect, PolicyDoc, Rule, SharedPolicy};
pub use resource::combine::CombineResource;
pub use resource::vnode::VirtualNodeResource;
pub use resource::{
    file::FileResource,
    folder::FolderResource,
    mem::MemResource,
    proc::{
        ProcResource,
        manager::ProcManager,
        supervisor::{ChildSpec, RestartPolicy, SupPolicy, Supervisor},
    },
    sock::SockResource,
};
pub use tool::ResourceTool;
pub use transport::{Chunk, ChunkStream, ChunkWriter, Dispatcher, Transport};

/// Convenience prelude.
pub mod prelude {
    pub use crate::action::{ResourceAction, ResourceEvent, ResourceOutput};
    pub use crate::client::{Resource, ResourceClient};
    pub use crate::error::{ResourceError, Result};
    pub use crate::explorer::{Explorer, Row, handler_for};
    pub use crate::handler::ResourceHandler;
    pub use crate::manager::ResourceManager;
    pub use crate::meta::{ResourceInfo, ResourceMeta, ResourceType};
    pub use crate::net::Net;
    pub use crate::policy::{PolicyDoc, SharedPolicy};
    pub use crate::resource::{
        combine::CombineResource,
        file::FileResource,
        folder::FolderResource,
        mem::MemResource,
        proc::{
            ProcResource,
            manager::ProcManager,
            supervisor::{ChildSpec, RestartPolicy, SupPolicy, Supervisor},
        },
        sock::SockResource,
        vnode::VirtualNodeResource,
    };
    pub use crate::tool::ResourceTool;
    pub use crate::transport::{Chunk, ChunkStream, ChunkWriter, Dispatcher, Transport};
}
