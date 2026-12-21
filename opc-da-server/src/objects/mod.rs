//! OPC DA server COM 对象（Server / Group / ConnectionPoint / 调度器）。
//!
//! - `ConnectionPoint<T>`：通用连接点（Group/Server 订阅推送的 sink 表）。
//! - `GroupObj`：`IOPCItemMgt` / `IOPCGroupStateMgt` / `IOPCSyncIO` / `IOPCAsyncIO2`（Refresh2）
//!   / `IConnectionPointContainer`。
//! - `ServerObj`：`IOPCServer` / `IOPCCommon` / `IConnectionPointContainer` / `IOPCItemProperties`
//!   / `IOPCBrowseServerAddressSpace`（flat + hierarchical）。
//! - `scheduler`：统一推送调度（时间轮 + worker 池，替 per-group 线程）。
//! - `publisher`：推送纯数据函数（`typed_sinks` / `push_data_change` / `push_shutdown`）。
//! - `browse`：`IEnumString`（browse item id 枚举器）。
//! - `item_properties`：item 属性单一事实源（id / vt / 描述 / 取值；IOPCItemProperties 与 IOPCBrowse 共用）。
//! - `enumerators`：`IEnumConnectionPoints` + `IEnumOPCItemAttributes` 实现。

mod browse;
pub(crate) mod browse_da3;
pub(crate) mod browse_filter;
pub(crate) mod connection_point;
mod enumerators;
mod group;
pub(crate) mod item_properties;
pub(crate) mod opc_error;
pub(crate) mod public_groups;
mod publisher;
pub mod scheduler;
mod server;

pub use browse::StringEnum;
pub use connection_point::{ConnectionPoint, ConnectionPointContainerHandle};
pub use enumerators::{ConnectionPointEnum, ItemAttributesEnum, ItemAttributesSnapshot};
pub use group::GroupObj;
pub use group::pwstr_to_string;
pub use server::ServerObj;
pub use server::notify_all_shutdown;
