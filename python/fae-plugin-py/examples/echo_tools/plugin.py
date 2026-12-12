from typing import Any
from fae_plugin import Context, Tools, ToolRequest, ToolResponse


class Echo(Tools):
    async def desc(self, ctx: Context, tool_name: str) -> dict[str, Any]:
        return {
            "name": tool_name,
            "description": "返回输入文本",
            "parameters": {
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "required": ["text"],
            },
        }

    async def exec(self, ctx: Context, request: ToolRequest) -> ToolResponse:
        arguments = request.arguments_json()
        if not isinstance(arguments, dict):
            raise ValueError("arguments must be an object")
        text = arguments.get("text")
        if not isinstance(text, str):
            raise ValueError("text must be a string")
        return ToolResponse.completed(text)
