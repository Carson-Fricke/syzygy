//! Fixed actions only. Selectors and input are JSON values, never source code.
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};

const INSPECT: &str = r#"
const selector = el => {
  const path = [];
  for (let n = el; n && n.nodeType === 1; n = n.parentElement) {
    if (n.id && document.querySelectorAll('#'+CSS.escape(n.id)).length === 1) {
      path.unshift('#'+CSS.escape(n.id)); break;
    }
    let i=1;
    for (let p=n.previousElementSibling; p; p=p.previousElementSibling) i++;
    path.unshift(CSS.escape(n.localName)+':nth-child('+i+')');
  }
  return path.join(' > ').slice(0,512);
};
const controls = [];
for (const el of document.querySelectorAll('a[href],button,input,select,textarea,[role=button],[contenteditable=true]')) {
  if (controls.length === 64) break;
  if (!el.getClientRects().length) continue;
  controls.push({selector:selector(el),kind:el.type||el.localName,
    label:(el.getAttribute('aria-label')||el.placeholder||el.innerText||el.title||'').slice(0,100)});
}
return {title: document.title.slice(0,256),url:location.href.slice(0,2048),state:document.readyState,
  text:(document.body?.innerText||'').slice(0,12000),controls};
"#;

pub(super) fn command(action: &PageAction, id: Id) -> std::result::Result<Value, String> {
    use PageAction::*;
    let operation = match action {
        Navigate(url) => return Ok(json!({"id":id,"op":"navigate","url":url.as_str()})),
        Back => "back",
        Forward => "forward",
        Reload => "reload",
        Console => "console",
        Network => "network",
        Close => return Err("Close is a tab operation".into()),
        Screenshot => {
            return Ok(
                json!({"id":id,"op":"cdp","method":"Page.captureScreenshot","params":{"format":"png","captureBeyondViewport":false}}),
            );
        }
        Snapshot | Scroll(_) | Click(_) | Fill { .. } => {
            let body = match action {
                Snapshot => INSPECT.to_owned(),
                Scroll(delta) => format!("scrollBy(0,{delta}); return scrollY;"),
                Click(selector) | Fill { selector, .. } => {
                    let mut body = format!(
                        "const e=document.querySelector({}); if(!e) throw Error('No matching element'); e.scrollIntoView({{block:'nearest'}}); e.focus(); ",
                        json!(selector)
                    );
                    if let Fill { text, .. } = action {
                        body.push_str(&format!("const text={};", json!(text)));
                        body.push_str(r#"
if (e.disabled || e.readOnly || ['file','password','hidden'].includes(e.type)) throw Error('Field cannot be filled');
if (e.isContentEditable) e.textContent=text;
else {
  const proto=e instanceof HTMLTextAreaElement ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
  Object.getOwnPropertyDescriptor(proto,'value').set.call(e,text);
}
e.dispatchEvent(new Event('input',{bubbles:true}));
e.dispatchEvent(new Event('change',{bubbles:true}));"#);
                    } else {
                        body.push_str("e.click();");
                    }
                    body.push_str("return 'OK';");
                    body
                }
                _ => unreachable!(),
            };
            return Ok(json!({"id":id,"op":"cdp","method":"Runtime.evaluate",
                "params":{"expression":format!("(()=>{{{body}}})()"),"returnByValue":true,"userGesture":matches!(action,Click(_)|Fill{..}),"timeout":5000}}));
        }
    };
    Ok(json!({"id":id,"op":operation}))
}

pub(super) fn output(
    request: &BrowserRequest,
    data: String,
) -> std::result::Result<String, ToolError> {
    use PageAction::*;
    let BrowserRequest::Tab {
        action: action @ (Snapshot | Click(_) | Fill { .. } | Scroll(_) | Screenshot),
        ..
    } = request
    else {
        return Ok(data);
    };
    let result: Value = serde_json::from_str(&data).map_err(|_| "Invalid browser response")?;
    if matches!(action, Screenshot) {
        let image = STANDARD
            .decode(result["data"].as_str().ok_or("Missing screenshot")?)
            .map_err(|_| "Invalid screenshot")?;
        let path = std::env::temp_dir().join(format!("syzygy-{}.png", Uuid::new_v4()));
        std::fs::write(&path, image).map_err(|e| e.to_string())?;
        return Ok(path.display().to_string());
    }
    if let Some(error) = result.get("exceptionDetails") {
        let reason = error["exception"]["description"]
            .as_str()
            .unwrap_or("Page action failed");
        return Err(ToolError::new(reason.chars().take(512).collect::<String>()));
    }
    let answer = &result["result"]["value"];
    Ok(answer
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| answer.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;
    #[test]
    fn fixed_actions_quote_input_and_reject_scripts() {
        let text = "');alert(1);//\n\"";
        let args = json!({"selector":"#a","text":text,"tab":3,"action":"fill"});
        let args = args.as_object().unwrap();
        let request = BrowserRequest::parse(args).unwrap();
        let BrowserRequest::Tab { id, action } = &request else {
            panic!()
        };
        let cmd = command(action, *id).unwrap();
        assert!(
            cmd["params"]["expression"]
                .as_str()
                .unwrap()
                .contains(&json!(text).to_string())
        );
        assert_eq!(cmd["method"], "Runtime.evaluate");
        assert!(
            BrowserRequest::parse(json!({"action":"evaluate","tab":3}).as_object().unwrap())
                .is_err()
        );
        assert_eq!(
            address("localhost:9000/app").unwrap(),
            "http://localhost:9000/app"
        );
        assert_eq!(address("example.com").unwrap(), "https://example.com/");
        assert!(address("file:///C:/").is_err());
        assert!(output(&request, json!({"exceptionDetails":{}}).to_string()).is_err());
    }
}
