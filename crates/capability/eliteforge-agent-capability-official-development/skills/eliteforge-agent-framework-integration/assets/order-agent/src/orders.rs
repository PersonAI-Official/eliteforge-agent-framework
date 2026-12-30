use async_trait::async_trait;
use eliteforge_agent_core::*;
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

pub struct ShopConfig {
    pub name: String,
    // Demo data. In production, replace with a host query service scoped to the account/tenant.
    pub orders: Arc<BTreeMap<String, String>>,
}

pub fn shop_pack(config: ShopConfig) -> CapabilityPackBuilder<ShopConfig> {
    CapabilityPackBuilder::new("shop", config)
}

pub struct ShopInstructions(String);

impl ShopInstructions {
    fn from_config(config: &ShopConfig) -> Self {
        Self(format!(
            "You are a customer support assistant for {}. Always call lookup_order when checking orders, and never guess an order's status. Answer concisely.",
            config.name,
        ))
    }
}

#[capability(
    pack = "shop", id = "shop.instructions",
    config = ShopConfig, factory = ShopInstructions::from_config
)]
#[async_trait]
impl ContextContributor for ShopInstructions {
    fn kind(&self) -> ContextSourceKind {
        ContextSourceKind::Instruction
    }
    fn block_id(&self) -> &str {
        "shop.instructions"
    }
    async fn contribute(&self, _: &ContextInput<'_>) -> Result<ContextBlock, AgentError> {
        Ok(ContextBlock::instructions(
            self.block_id(),
            vec![Message::system(self.0.clone())],
        ))
    }
}

struct LookupOrder(Arc<BTreeMap<String, String>>);

#[async_trait]
impl Tool for LookupOrder {
    async fn call(&self, arguments: Value, context: &RunContext) -> Result<ToolOutput, ToolError> {
        if context.is_cancelled() {
            return Err(ToolError::Failed("Order lookup was cancelled".into()));
        }
        let id = arguments["order_id"]
            .as_str()
            .ok_or_else(|| ToolError::Failed("order_id must be a string".into()))?;
        Ok(match self.0.get(id) {
            Some(status) => ToolOutput::text(format!("Order {id}: {status}")),
            None => ToolOutput::error(format!("Order {id} not found")),
        })
    }
}

#[capability_factory(pack = "shop", id = "shop.orders", config = ShopConfig)]
fn order_tools(config: &ShopConfig) -> ToolBindingPlugin {
    ToolBindingPlugin::new(
        "shop.orders",
        ToolBinding::new(
            ToolDescriptor::new(
                "shop.orders.lookup",
                "lookup_order",
                "Look up order status by order ID",
                json!({
                    "type": "object",
                    "properties": {"order_id": {"type": "string"}},
                    "required": ["order_id"],
                    "additionalProperties": false
                }),
            )
            .with_operation_kind(ToolOperationKind::Query),
            LookupOrder(config.orders.clone()),
        ),
    )
}
